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

/// Buffers and bind groups for the GPU BLAKE3 + GEMM mining pipeline.
struct WgpuMineBuffers {
    dim: u32,
    count: usize,
    params: wgpu::Buffer,
    seeds: wgpu::Buffer,
    commits: wgpu::Buffer,
    work: wgpu::Buffer,
    staging: wgpu::Buffer,
    bg: wgpu::BindGroup,
    gemm_bg: wgpu::BindGroup,
    #[cfg(test)]
    abc: [wgpu::Buffer; 3],
}

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct MineParamsGpu {
    dim: u32,
    count: u32,
}

pub struct WgpuBackend {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub pipeline: wgpu::ComputePipeline,
    pub bind_group_layout: wgpu::BindGroupLayout,
    pub adapter_name: String,
    pub backend_name: String,
    pub adapter_vendor: u32,
    pub adapter_device: u32,
    pub adapter_driver: String,
    pub adapter_driver_info: String,
    buffers: Mutex<Option<GemmBuffers>>,
    mine_layout: wgpu::BindGroupLayout,
    xof_pipeline: wgpu::ComputePipeline,
    commit_pipeline: wgpu::ComputePipeline,
    work_pipeline: wgpu::ComputePipeline,
    mine_buffers: Mutex<Option<WgpuMineBuffers>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendChoice {
    Auto,
    Vulkan,
    Metal,
    Dx12,
    Cuda,
    Cpu,
}

impl BackendChoice {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Vulkan => "vulkan",
            Self::Metal => "metal",
            Self::Dx12 => "dx12",
            Self::Cuda => "cuda",
            Self::Cpu => "cpu",
        }
    }
}

impl std::fmt::Display for BackendChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for BackendChoice {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "vulkan" => Ok(Self::Vulkan),
            "metal" => Ok(Self::Metal),
            "dx12" => Ok(Self::Dx12),
            "cuda" => Ok(Self::Cuda),
            "cpu" => Ok(Self::Cpu),
            other => Err(format!(
                "unknown backend {other:?}; expected auto, vulkan, metal, dx12, cuda, or cpu"
            )),
        }
    }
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
        Self::new_selected(BackendChoice::Auto).unwrap_or(Self::CpuFallback)
    }

    /// Initialize a specific backend. `Auto` keeps the safe fallback behavior;
    /// an explicitly requested backend fails instead of falling back to CPU,
    /// so hardware tests cannot silently pass on the CPU reference.
    pub fn new_selected(choice: BackendChoice) -> Result<Self> {
        match choice {
            BackendChoice::Auto => {
                #[cfg(feature = "cuda")]
                if cuda::available() {
                    return Ok(Self::Cuda);
                }
                Ok(
                    pollster::block_on(Self::try_init_wgpu(wgpu::Backends::PRIMARY))
                        .unwrap_or(Self::CpuFallback),
                )
            }
            BackendChoice::Cpu => Ok(Self::CpuFallback),
            BackendChoice::Cuda => {
                #[cfg(feature = "cuda")]
                {
                    anyhow::ensure!(
                        cuda::available(),
                        "CUDA backend requested but no CUDA device is available"
                    );
                    Ok(Self::Cuda)
                }
                #[cfg(not(feature = "cuda"))]
                {
                    anyhow::bail!(
                        "CUDA backend requested but this build has no cuda feature; rebuild with --features cuda"
                    )
                }
            }
            BackendChoice::Vulkan => {
                pollster::block_on(Self::try_init_wgpu(wgpu::Backends::VULKAN))
                    .map_err(|e| anyhow::anyhow!("Vulkan backend unavailable: {e}"))
            }
            BackendChoice::Metal => pollster::block_on(Self::try_init_wgpu(wgpu::Backends::METAL))
                .map_err(|e| anyhow::anyhow!("Metal backend unavailable: {e}")),
            BackendChoice::Dx12 => pollster::block_on(Self::try_init_wgpu(wgpu::Backends::DX12))
                .map_err(|e| anyhow::anyhow!("DX12 backend unavailable: {e}")),
        }
    }

    async fn try_init_wgpu(backends: wgpu::Backends) -> Result<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..Default::default()
        });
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

        // GPU hashing pipelines (see blake3_gpu.wgsl): matrix XOF, output
        // commitment tree and work hash, so the CPU only derives seeds.
        let b3_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("blake3_gpu"),
            source: wgpu::ShaderSource::Wgsl(include_str!("blake3_gpu.wgsl").into()),
        });
        let mine_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mine_bgl"),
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
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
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
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 6,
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
        let mine_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("mine_pipeline_layout"),
            bind_group_layouts: &[&mine_layout],
            push_constant_ranges: &[],
        });
        let xof_pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("xof_pipeline"),
            layout: Some(&mine_pipeline_layout),
            module: &b3_shader,
            entry_point: "xof_main",
            compilation_options: Default::default(),
            cache: None,
        });
        let commit_pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("commit_pipeline"),
            layout: Some(&mine_pipeline_layout),
            module: &b3_shader,
            entry_point: "commit_main",
            compilation_options: Default::default(),
            cache: None,
        });
        let work_pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("work_pipeline"),
            layout: Some(&mine_pipeline_layout),
            module: &b3_shader,
            entry_point: "work_main",
            compilation_options: Default::default(),
            cache: None,
        });

        Ok(Self::Wgpu(Box::new(WgpuBackend {
            device,
            queue,
            pipeline,
            bind_group_layout,
            adapter_name: info.name.clone(),
            backend_name: format!("{:?}", info.backend),
            adapter_vendor: info.vendor,
            adapter_device: info.device,
            adapter_driver: info.driver.clone(),
            adapter_driver_info: info.driver_info.clone(),
            buffers: Mutex::new(None),
            mine_layout,
            xof_pipeline,
            commit_pipeline,
            work_pipeline,
            mine_buffers: Mutex::new(None),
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

    /// Detailed adapter information for benchmark reports.
    pub fn detail(&self) -> String {
        match self {
            Self::Wgpu(gpu) => format!(
                "{} | {} | vendor 0x{:04x} device 0x{:04x} | driver {} {}",
                gpu.adapter_name,
                gpu.backend_name,
                gpu.adapter_vendor,
                gpu.adapter_device,
                gpu.adapter_driver,
                gpu.adapter_driver_info
            ),
            #[cfg(feature = "cuda")]
            Self::Cuda => "CUDA (NVIDIA, dp4a INT8; see nvidia-smi for driver version)".to_string(),
            Self::CpuFallback => "CPU Fallback".to_string(),
        }
    }

    pub fn is_cpu_fallback(&self) -> bool {
        matches!(self, Self::CpuFallback)
    }

    /// Full mining batch on the GPU: matrix XOF, GEMM, output commitment and
    /// work hash. Returns `None` when the backend has no GPU batch path, in
    /// which case the miner uses the CPU reference loop. The caller must verify
    /// a winning item with the CPU reference before submitting it.
    #[cfg_attr(not(feature = "cuda"), allow(unused_variables))]
    pub fn mine_batch_hashes(&self, seeds: &[Hash], dim: u32) -> Option<(Vec<Hash>, Vec<Hash>)> {
        // The GPU XOF kernels pack 4 bytes per u32 and assume the consensus
        // 64x64 shape (dim % 64 == 0). Refuse any other shape before touching a
        // backend so a caller cannot ask a kernel to write past its buffers.
        if dim != consensus::POUW_MATRIX_DIM {
            return None;
        }
        match self {
            Self::Wgpu(gpu) => Self::wgpu_mine_batch(gpu, seeds, dim),
            #[cfg(feature = "cuda")]
            Self::Cuda => cuda::mine_batch(seeds, dim),
            _ => None,
        }
    }

    /// Compute C = A * B (N x N, INT8 -> INT32) using GPU (if available) or CPU fallback.
    pub fn gemm_int8(&self, a: &[i8], b: &[i8], dim: u32) -> Vec<i32> {
        // Through the batch entry point: it carries the buffer-length check that
        // the raw GPU wrappers do not repeat.
        self.gemm_int8_batch(a, b, dim, 1)
    }

    /// Compute `count` independent N x N GEMMs in one backend call.
    ///
    /// `a` and `b` hold `count` matrices packed back to back and the result is
    /// the concatenation of the `count` outputs. One launch and one
    /// synchronisation serve the whole batch, amortising the per-call overhead
    /// that otherwise dominates at the 64x64 mining dimension. Non-GPU backends
    /// loop.
    ///
    /// The buffer lengths are checked here, at the boundary every backend shares.
    /// The GPU kernels copy `dim*dim*count` bytes per operand without re-checking,
    /// so a short slice would be an out-of-bounds host read rather than a panic.
    ///
    /// # Panics
    /// Panics when `a` or `b` is shorter than `dim*dim*count` bytes.
    pub fn gemm_int8_batch(&self, a: &[i8], b: &[i8], dim: u32, count: usize) -> Vec<i32> {
        let need = (dim as usize)
            .saturating_mul(dim as usize)
            .saturating_mul(count);
        assert!(
            a.len() >= need && b.len() >= need,
            "GEMM buffers too short: need {need} bytes each for dim {dim} x {count}, got {} and {}",
            a.len(),
            b.len()
        );
        match self {
            Self::Wgpu(gpu) => Self::wgpu_gemm(gpu, a, b, dim, count),
            #[cfg(feature = "cuda")]
            Self::Cuda => cuda::gemm_batch(a, b, dim, count).unwrap_or_else(|| {
                // A lost device or failed launch must degrade to the CPU
                // reference instead of panicking the mining process (S23).
                cpu_gemm_batch(a, b, dim, count)
            }),
            Self::CpuFallback => cpu_gemm_batch(a, b, dim, count),
        }
    }

    /// One GPU attempt's `(commitment, work_hash)`, sampled only occasionally, so
    /// the mining loop can confirm the card still agrees with the CPU reference.
    /// Returns `None` for backends without a GPU mining pipeline (nothing to check).
    fn gpu_health_probe(&self, seed: &Hash, dim: u32) -> Option<(Hash, Hash)> {
        // About one probe per 256 batches: negligible cost, but a broken card is
        // caught within seconds instead of never.
        static PROBE_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = PROBE_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !n.is_multiple_of(256) {
            return None;
        }
        let batch = self.mine_batch_hashes(std::slice::from_ref(seed), dim)?;
        Some((batch.0[0], batch.1[0]))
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

    /// Full mining batch on the wgpu GPU: BLAKE3 XOF matrices, GEMM, output
    /// commitment tree and work hash. `dim` must be the consensus dimension.
    fn wgpu_mine_batch(
        gpu: &WgpuBackend,
        seeds: &[Hash],
        dim: u32,
    ) -> Option<(Vec<Hash>, Vec<Hash>)> {
        if dim != consensus::POUW_MATRIX_DIM {
            return None;
        }
        let count = seeds.len();
        let mat = (dim as usize) * (dim as usize);
        let mw = mat / 4;
        let device = &gpu.device;
        let queue = &gpu.queue;

        let mut cache = gpu.mine_buffers.lock().unwrap();
        if cache
            .as_ref()
            .is_none_or(|b| b.dim != dim || b.count < count)
        {
            let storage = wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC;
            let buffer = |label: &str, size: u64, usage: wgpu::BufferUsages| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size,
                    usage,
                    mapped_at_creation: false,
                })
            };
            let params = buffer(
                "mine_params",
                8,
                wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            );
            let seeds_buf = buffer(
                "mine_seeds",
                (count * 32) as u64,
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            );
            let a = buffer("mine_a", (mw * count * 4) as u64, storage);
            let b = buffer("mine_b", (mw * count * 4) as u64, storage);
            let c = buffer("mine_c", (mat * count * 4) as u64, storage);
            let commits = buffer(
                "mine_commits",
                (count * 32) as u64,
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            );
            let work = buffer(
                "mine_work",
                (count * 32) as u64,
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            );
            let staging = buffer(
                "mine_staging",
                (count * 64) as u64,
                wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            );
            let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("mine_bg"),
                layout: &gpu.mine_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: params.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: seeds_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: a.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: b.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: c.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: commits.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 6,
                        resource: work.as_entire_binding(),
                    },
                ],
            });
            // The existing GEMM layout: params, a (read), b (read), c (write).
            let gemm_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("mine_gemm_bg"),
                layout: &gpu.bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: params.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: a.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: b.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: c.as_entire_binding(),
                    },
                ],
            });
            *cache = Some(WgpuMineBuffers {
                dim,
                count,
                params,
                seeds: seeds_buf,
                commits,
                work,
                staging,
                bg,
                gemm_bg,
                #[cfg(test)]
                abc: [a, b, c],
            });
        }
        let bufs = cache.as_ref().unwrap();

        queue.write_buffer(
            &bufs.params,
            0,
            bytemuck::bytes_of(&MineParamsGpu {
                dim,
                count: count as u32,
            }),
        );
        let mut seed_words = Vec::with_capacity(count * 8);
        for s in seeds {
            for c in s.chunks(4) {
                seed_words.push(u32::from_le_bytes([c[0], c[1], c[2], c[3]]));
            }
        }
        queue.write_buffer(&bufs.seeds, 0, bytemuck::cast_slice(&seed_words));

        let xof_blocks = (2 * mat).div_ceil(64);
        let xof_groups = xof_blocks.div_ceil(64);
        let wg = dim.div_ceil(64);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
            pass.set_pipeline(&gpu.xof_pipeline);
            pass.set_bind_group(0, &bufs.bg, &[]);
            pass.dispatch_workgroups(xof_groups as u32, count as u32, 1);
        }
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
            pass.set_pipeline(&gpu.pipeline);
            pass.set_bind_group(0, &bufs.gemm_bg, &[]);
            pass.dispatch_workgroups(wg, wg, count as u32);
        }
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
            pass.set_pipeline(&gpu.commit_pipeline);
            pass.set_bind_group(0, &bufs.bg, &[]);
            pass.dispatch_workgroups(count as u32, 1, 1);
        }
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
            pass.set_pipeline(&gpu.work_pipeline);
            pass.set_bind_group(0, &bufs.bg, &[]);
            pass.dispatch_workgroups(count as u32, 1, 1);
        }
        let bytes = (count * 32) as u64;
        encoder.copy_buffer_to_buffer(&bufs.commits, 0, &bufs.staging, 0, bytes);
        encoder.copy_buffer_to_buffer(&bufs.work, 0, &bufs.staging, bytes, bytes);
        queue.submit(Some(encoder.finish()));

        let total = (count * 64) as u64;
        let slice = bufs.staging.slice(..total);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        device.poll(wgpu::Maintain::Wait);
        rx.recv().unwrap().unwrap();

        let data = slice.get_mapped_range();
        let to_hashes = |bytes: &[u8]| -> Vec<Hash> {
            (0..count)
                .map(|i| {
                    let mut h = [0u8; 32];
                    h.copy_from_slice(&bytes[i * 32..(i + 1) * 32]);
                    h
                })
                .collect()
        };
        let commits = to_hashes(&data[..count * 32]);
        let work = to_hashes(&data[count * 32..]);
        drop(data);
        bufs.staging.unmap();
        Some((commits, work))
    }
}

fn cpu_gemm_batch(a: &[i8], b: &[i8], dim: u32, count: usize) -> Vec<i32> {
    let mat = (dim as usize) * (dim as usize);
    let mut out = Vec::with_capacity(mat * count);
    for i in 0..count {
        let start = i * mat;
        let one = gemm_cpu(&a[start..start + mat], &b[start..start + mat], dim);
        out.extend_from_slice(&one);
    }
    out
}

#[cfg(feature = "cuda")]
mod cuda {
    use crate::Hash;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Set on the first CUDA failure (device loss, failed allocation, launch
    /// error). The backend then takes the CPU fallback path for the rest of
    /// the process instead of aborting or retrying a dead device forever.
    static CUDA_DISABLED: AtomicBool = AtomicBool::new(false);

    fn disable(reason: &str) {
        if !CUDA_DISABLED.swap(true, Ordering::Relaxed) {
            eprintln!("mining: CUDA backend failed ({reason}); continuing on the CPU path");
        }
    }

    extern "C" {
        fn pearlite_cuda_available() -> i32;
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

    pub fn failed() -> bool {
        CUDA_DISABLED.load(Ordering::Relaxed)
    }

    pub fn available() -> bool {
        !CUDA_DISABLED.load(Ordering::Relaxed) && unsafe { pearlite_cuda_available() == 1 }
    }

    /// Matrix XOF + GEMM + output/work hashes for a whole batch of seeds.
    pub fn mine_batch(seeds: &[Hash], dim: u32) -> Option<(Vec<Hash>, Vec<Hash>)> {
        if CUDA_DISABLED.load(Ordering::Relaxed) || dim != consensus::POUW_MATRIX_DIM {
            return None;
        }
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
            disable(&format!("mining batch returned code {rc}"));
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

    /// Returns `None` after disabling the CUDA path on any runtime error
    /// (including device loss) so the caller can fall back to the CPU.
    pub fn gemm_batch(a: &[i8], b: &[i8], dim: u32, count: usize) -> Option<Vec<i32>> {
        if CUDA_DISABLED.load(Ordering::Relaxed) {
            return None;
        }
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
        if rc != 0 {
            disable(&format!("GEMM batch returned code {rc}"));
            return None;
        }
        Some(c)
    }
}

/// Total PoUW attempts (one GEMM plus its hashing) performed by this process.
/// Diagnostic only: lets miners report an effective PRLT H/s.
static MINE_ATTEMPTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Set when the GPU mining path returns a result the CPU reference disagrees
/// with. Mining then stays on the CPU path for the rest of the process: a GPU
/// that is not bit-exact would otherwise search forever without a valid share.
static GPU_MINING_DISABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether the GPU mining path was turned off after a mismatch.
pub fn gpu_mining_disabled() -> bool {
    GPU_MINING_DISABLED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether a GPU path failed or was turned off, so mining has dropped to the CPU.
pub fn gpu_failed() -> bool {
    #[cfg(feature = "cuda")]
    if cuda::failed() {
        return true;
    }
    gpu_mining_disabled()
}

/// Turn the GPU mining path off once, explaining why, and leave the CPU path to
/// finish the search. Bit-exactness is a consensus requirement (AGENTS rule 1),
/// so a mismatch must degrade loudly rather than silently.
fn disable_gpu_mining() {
    if !GPU_MINING_DISABLED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!(
            "mining: the GPU result differs from the CPU reference; mining continues on \
             the CPU path. Please report your GPU and driver."
        );
    }
}

/// CPU reference `(commitment, work_hash)` for one attempt, used by the health
/// probe and by the winner check.
fn cpu_reference_hash(seed: &Hash, dim: u32) -> (Hash, Hash) {
    let n = dim as usize;
    let mat = n * n;
    let mut a = vec![0i8; mat];
    let mut b = vec![0i8; mat];
    generate_matrices_into(seed, dim, &mut a, &mut b);
    let c = gemm_cpu(&a, &b, dim);
    let commitment = hash_i32_output(&c);
    (commitment, compute_work_hash(seed, &commitment))
}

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

#[derive(Debug, Clone)]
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
    // Nonces per backend call. One batched launch amortises the launch and
    // synchronise cost that dominates at 64x64. On a GTX 1080 (Vulkan, full GPU
    // pipeline) 64 gave 120k attempts/s, 1024 gave 331k and 4096 gave 355k, so
    // 1024 keeps most of the gain with ~24 MB of buffers and ~3 ms per batch.
    // The CPU path keeps 64 so it still notices a new job quickly. Tunable
    // because the best size depends on the card.
    let default_batch = match backend {
        ComputeBackend::CpuFallback => 64usize,
        _ => 1024,
    };
    let batch = std::env::var("PEARLITE_MINE_BATCH")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| (1..=4096).contains(n))
        .unwrap_or(default_batch);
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
        // A GPU that is subtly not bit-exact never yields a candidate under the
        // target, so "verify the winner" alone would never run and mining would
        // loop forever with no signal. Cross-check one attempt periodically.
        if let Some(gpu) = backend.gpu_health_probe(&seeds[0], matrix_dim) {
            if gpu != cpu_reference_hash(&seeds[0], matrix_dim) {
                disable_gpu_mining();
            }
        }

        let gpu_batch = if GPU_MINING_DISABLED.load(Ordering::Relaxed) {
            None
        } else {
            backend.mine_batch_hashes(&seeds, matrix_dim)
        };
        if let Some((commitments, work_hashes)) = gpu_batch {
            let mut mismatch = false;
            for i in 0..batch {
                if work_hashes[i] <= accept {
                    // Never submit unverified GPU output: re-derive the winning
                    // attempt with the CPU reference and compare.
                    let mut a = vec![0i8; mat];
                    let mut b = vec![0i8; mat];
                    generate_matrices_into(&seeds[i], matrix_dim, &mut a, &mut b);
                    let c = gemm_cpu(&a, &b, matrix_dim);
                    let (commitment, work_hash) = cpu_reference_hash(&seeds[i], matrix_dim);
                    if commitment != commitments[i] || work_hash != work_hashes[i] {
                        disable_gpu_mining();
                        mismatch = true;
                        break;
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
                    MINE_ATTEMPTS.fetch_add(batch as u64, Ordering::Relaxed);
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
            if !mismatch {
                MINE_ATTEMPTS.fetch_add(batch as u64, Ordering::Relaxed);
                nonce = nonce.wrapping_add(batch as u64);
                continue;
            }
            // The GPU batch is discarded and this same batch is recomputed on
            // the CPU path below, so count it only there (once per attempt).
        }

        // CPU reference path (backends without a GPU mining pipeline).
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
    // One H is one INT8 multiply-accumulate, so a dim x dim x dim GEMM is
    // dim^3 MACs, not 2 * dim^3 operations. GOPS and PRLT H/s use the same unit.
    let macs_per_iter = (dim as f64).powi(3);
    let gops = (macs_per_iter * (iters as f64)) / total_secs / 1e9;

    BenchmarkReport {
        backend_desc: backend.description(),
        dim,
        iters,
        total_secs,
        gops,
        bit_exact_cpu_match,
    }
}

/// Run a few consensus-size mining attempts through the full GPU pipeline and
/// compare every commitment and work hash with the CPU reference. Returns
/// `None` when the backend has no GPU batch path (CPU fallback).
pub fn verify_mining_pipeline(backend: &ComputeBackend, count: usize) -> Option<bool> {
    let dim = consensus::POUW_MATRIX_DIM;
    let seeds: Vec<Hash> = (0..count)
        .map(|i| {
            let mut seed = [0u8; 32];
            seed[..8].copy_from_slice(&(i as u64).to_le_bytes());
            seed[8..16].copy_from_slice(&0x9e37_79b9_7f4a_7c15_u64.to_le_bytes());
            seed
        })
        .collect();
    let (commitments, work_hashes) = backend.mine_batch_hashes(&seeds, dim)?;
    if commitments.len() != count || work_hashes.len() != count {
        return Some(false);
    }
    for (i, seed) in seeds.iter().enumerate() {
        let (a, b) = generate_matrices(seed, dim);
        let c = gemm_cpu(&a, &b, dim);
        let commitment = hash_i32_output(&c);
        let work_hash = compute_work_hash(seed, &commitment);
        if commitments[i] != commitment || work_hashes[i] != work_hash {
            return Some(false);
        }
    }
    Some(true)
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
/// Re-execute a paid job on `backend`.
///
/// The payload is validated first: the GPU paths copy `dim*dim` bytes per matrix
/// without re-checking the buffer length, so an unvalidated short payload would be
/// an out-of-bounds host read (AGENTS rule 1 territory). Callers on the consensus
/// path still use `consensus::execute_compute_job_cpu`, which validates too.
pub fn execute_compute_job(
    backend: &ComputeBackend,
    payload: &ComputeJobPayload,
) -> Result<(Hash, Vec<i32>, Vec<Hash>)> {
    payload.validate()?;
    let mut current_b = payload.input_b.clone();
    let mut layer_roots = Vec::with_capacity(payload.layers as usize);
    let mut last_c = Vec::new();
    let layers = payload.layers.max(1);

    for _ in 0..layers {
        last_c = backend.gemm_int8(&payload.weights_a, &current_b, payload.dim);
        layer_roots.push(hash_i32_output(&last_c));
        current_b = last_c.iter().map(|&v| (v >> 8) as i8).collect();
    }

    let output_hash = *layer_roots
        .last()
        .ok_or_else(|| anyhow::anyhow!("job has no layers"))?;
    Ok((output_hash, last_c, layer_roots))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn require_gpu() -> bool {
        std::env::var_os("PEARLITE_REQUIRE_GPU").is_some()
    }

    /// Use `PEARLITE_BACKEND` (default auto) and fail when hardware tests asked
    /// for a GPU but only the CPU fallback initialized.
    fn test_backend() -> ComputeBackend {
        let choice = std::env::var("PEARLITE_BACKEND")
            .ok()
            .map(|s| s.parse::<BackendChoice>().unwrap_or_else(|e| panic!("{e}")))
            .unwrap_or(BackendChoice::Auto);
        let backend = ComputeBackend::new_selected(choice)
            .unwrap_or_else(|e| panic!("backend {choice}: {e}"));
        if require_gpu() && backend.is_cpu_fallback() {
            panic!("PEARLITE_REQUIRE_GPU is set but the backend fell back to CPU");
        }
        backend
    }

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
    fn test_gpu_mining_batch_requires_consensus_dimension() {
        let backend = test_backend();
        let seed = [7u8; 32];
        for dim in [
            1u32,
            32,
            consensus::POUW_MATRIX_DIM - 1,
            consensus::POUW_MATRIX_DIM + 1,
        ] {
            assert!(
                backend
                    .mine_batch_hashes(std::slice::from_ref(&seed), dim)
                    .is_none(),
                "non-consensus dimension {dim} must be refused"
            );
        }
    }

    #[test]
    fn test_backend_matches_cpu_exact() {
        let backend = test_backend();
        assert!(run_benchmark(&backend, 32, 1).bit_exact_cpu_match);
        // Non-multiple of 16 tile size
        assert!(run_benchmark(&backend, 37, 1).bit_exact_cpu_match);
        // Ragged edges across multiple 64-wide workgroup blocks
        assert!(run_benchmark(&backend, 65, 1).bit_exact_cpu_match);
        assert!(run_benchmark(&backend, 100, 1).bit_exact_cpu_match);
    }

    #[test]
    fn test_batched_gemm_matches_individual_calls() {
        let backend = test_backend();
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

    /// Read back the first `len` bytes of a mining buffer (debug only).
    fn read_mine_buffer(gpu: &WgpuBackend, which: usize, len: u64) -> Vec<u8> {
        let cache = gpu.mine_buffers.lock().unwrap();
        let src = &cache.as_ref().unwrap().abc[which];
        let dst = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: len,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut enc = gpu.device.create_command_encoder(&Default::default());
        enc.copy_buffer_to_buffer(src, 0, &dst, 0, len);
        gpu.queue.submit(Some(enc.finish()));
        let slice = dst.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        gpu.device.poll(wgpu::Maintain::Wait);
        let out = slice.get_mapped_range().to_vec();
        out
    }

    /// Mining throughput per batch size. Run on purpose only:
    /// `cargo test -j 8 --release -p pouw-miner bench_mining -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_mining_batch_sizes() {
        let backend = test_backend();
        println!("backend: {}", backend.description());
        let sizes = std::env::var("BENCH_BATCHES").unwrap_or("16,64,256,1024".into());
        let secs: u64 = std::env::var("BENCH_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(6);
        for size in sizes.split(',') {
            // SAFETY: single-threaded test setup; read by mine_header_until.
            unsafe { std::env::set_var("PEARLITE_MINE_BATCH", size) };
            let stop = std::sync::atomic::AtomicBool::new(false);
            let before = mining_attempts();
            let cpu_before = cpu_seconds();
            let start = std::time::Instant::now();
            std::thread::scope(|s| {
                s.spawn(|| {
                    std::thread::sleep(std::time::Duration::from_secs(secs));
                    stop.store(true, std::sync::atomic::Ordering::Relaxed);
                });
                let found = mine_header_until(
                    &backend,
                    MineParams {
                        height: 1,
                        prev_hash: [1; 32],
                        merkle_root: [2; 32],
                        timestamp: 3,
                        difficulty_target: [0; 32],
                        mode: PouwMode::FallbackGemm,
                        matrix_dim: consensus::POUW_MATRIX_DIM,
                        accept_target: None,
                        nonce_start: 0,
                    },
                    &stop,
                );
                assert!(found.is_none());
            });
            let elapsed = start.elapsed().as_secs_f64();
            let attempts = mining_attempts() - before;
            let cpu = match (cpu_seconds(), cpu_before) {
                (Some(after), Some(before)) => format!("{:.2}", (after - before) / elapsed),
                _ => "n/a".to_string(),
            };
            let ghps =
                attempts as f64 / elapsed * (consensus::POUW_MATRIX_DIM as f64).powi(3) / 1e9;
            println!(
                "batch {size:>5}: {:>9.0} attempts/s, {:>6.1} PRLT GH/s, CPU cores {cpu}, gpu path {}",
                attempts as f64 / elapsed,
                ghps,
                if gpu_mining_disabled() { "OFF" } else { "on" },
            );
        }
    }

    /// User plus system CPU time of this process, in seconds (Linux only).
    fn cpu_seconds() -> Option<f64> {
        #[cfg(target_os = "linux")]
        {
            let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
            let fields: Vec<&str> = stat
                .rsplit(')')
                .next()
                .unwrap_or("")
                .split_whitespace()
                .collect();
            let ticks = |i: usize| {
                fields
                    .get(i)
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(0.0)
            };
            Some((ticks(11) + ticks(12)) / 100.0)
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    #[test]
    fn test_gpu_mine_stages_match_cpu() {
        let ComputeBackend::Wgpu(gpu) = test_backend() else {
            return;
        };
        let dim = consensus::POUW_MATRIX_DIM;
        let n = (dim * dim) as usize;
        let seeds = [[1u8; 32], [2u8; 32]];
        ComputeBackend::wgpu_mine_batch(&gpu, &seeds, dim).unwrap();
        let (a, b) = generate_matrices(&seeds[0], dim);
        let ga = read_mine_buffer(&gpu, 0, n as u64);
        let gb = read_mine_buffer(&gpu, 1, n as u64);
        let a_bytes: Vec<u8> = a.iter().map(|&x| x as u8).collect();
        let b_bytes: Vec<u8> = b.iter().map(|&x| x as u8).collect();
        let first_diff = |x: &[u8], y: &[u8]| x.iter().zip(y).position(|(p, q)| p != q);
        assert_eq!(first_diff(&ga, &a_bytes), None, "matrix A");
        assert_eq!(first_diff(&gb, &b_bytes), None, "matrix B");
        let gc = read_mine_buffer(&gpu, 2, (n * 4) as u64);
        let c = gemm_cpu(&a, &b, dim);
        let c_bytes: Vec<u8> = c.iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(first_diff(&gc, &c_bytes), None, "GEMM output");
    }

    #[test]
    fn test_gpu_mine_batch_matches_cpu() {
        let backend = test_backend();
        let dim = consensus::POUW_MATRIX_DIM;
        // A large batch, then a smaller one that reuses the cached buffers.
        for n in [37u64, 5] {
            let seeds: Vec<Hash> = (0..n)
                .map(|i| *blake3::hash(&(i * 7919 + n).to_le_bytes()).as_bytes())
                .collect();
            let Some((commitments, work_hashes)) = backend.mine_batch_hashes(&seeds, dim) else {
                assert!(
                    backend.is_cpu_fallback(),
                    "a selected GPU backend returned no mining batch"
                );
                return;
            };
            for i in 0..seeds.len() {
                let (a, b) = generate_matrices(&seeds[i], dim);
                let c = gemm_cpu(&a, &b, dim);
                let commitment = hash_i32_output(&c);
                assert_eq!(commitments[i], commitment, "batch {n}: commitment {i}");
                assert_eq!(
                    work_hashes[i],
                    compute_work_hash(&seeds[i], &commitment),
                    "batch {n}: work hash {i}"
                );
            }
        }
    }

    #[test]
    fn test_mining_pipeline_matches_cpu() {
        let backend = test_backend();
        if backend.is_cpu_fallback() {
            return;
        }
        assert_eq!(verify_mining_pipeline(&backend, 3), Some(true));
    }

    #[test]
    fn test_compute_job_determinism() {
        let backend = test_backend();
        let dim = 16u32;
        let (a, b) = generate_matrices(&[7u8; 32], dim);
        let payload = ComputeJobPayload {
            dim,
            layers: 3,
            weights_a: a,
            input_b: b,
        };
        let (gpu_hash, gpu_out, gpu_roots) =
            execute_compute_job(&backend, &payload).expect("payload is valid");
        let (cpu_hash, cpu_out, cpu_roots) =
            execute_compute_job(&ComputeBackend::CpuFallback, &payload).expect("payload is valid");
        assert_eq!(gpu_hash, cpu_hash);
        assert_eq!(gpu_out, cpu_out);
        assert_eq!(gpu_roots, cpu_roots);
        assert_eq!(gpu_hash, *gpu_roots.last().unwrap());
    }

    /// Mining runs on threads that exit and are replaced. Device scratch must be
    /// reused across them, or device memory fills up and CUDA mining stops.
    #[cfg(feature = "cuda")]
    #[test]
    fn test_cuda_mine_scratch_is_reused_across_threads() {
        extern "C" {
            fn pearlite_cuda_debug_mine_states() -> i32;
        }
        if !cuda::available() {
            assert!(std::env::var_os("PEARLITE_REQUIRE_GPU").is_none());
            return;
        }
        for i in 0..64u8 {
            std::thread::spawn(move || {
                cuda::mine_batch(&[[i; 32]; 4], consensus::POUW_MATRIX_DIM).expect("cuda batch");
            })
            .join()
            .unwrap();
        }
        // Other CUDA tests may hold a state at the same moment.
        let states = unsafe { pearlite_cuda_debug_mine_states() };
        assert!(
            states <= 8,
            "{states} scratch states for 64 short-lived threads"
        );
    }
}
