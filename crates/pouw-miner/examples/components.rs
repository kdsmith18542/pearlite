//! Component timing: seed/matrix generation, batched GEMM, output hash.
use pouw_miner::ComputeBackend;
use std::time::Instant;

fn main() {
    let backend = ComputeBackend::new_auto();
    println!("backend: {}", backend.description());
    let dim = consensus::POUW_MATRIX_DIM;
    let mat = (dim as usize) * (dim as usize);
    let batch = 64usize;
    let iters = 100usize;

    let seeds: Vec<[u8; 32]> = (0..batch)
        .map(|i| {
            let mut s = [0u8; 32];
            s[..8].copy_from_slice(&(i as u64).to_le_bytes());
            s
        })
        .collect();

    // Generation + packing into one batch buffer.
    let t = Instant::now();
    for _ in 0..iters {
        let mut a_all = Vec::with_capacity(mat * batch);
        let mut b_all = Vec::with_capacity(mat * batch);
        for s in &seeds {
            let (a, b) = consensus::generate_matrices(s, dim);
            a_all.extend_from_slice(&a);
            b_all.extend_from_slice(&b);
        }
        std::hint::black_box((a_all, b_all));
    }
    let gen = t.elapsed().as_secs_f64() / iters as f64 * 1e6;

    // Batched GEMM on prebuilt matrices.
    let mut a_all = Vec::with_capacity(mat * batch);
    let mut b_all = Vec::with_capacity(mat * batch);
    for s in &seeds {
        let (a, b) = consensus::generate_matrices(s, dim);
        a_all.extend_from_slice(&a);
        b_all.extend_from_slice(&b);
    }
    let t = Instant::now();
    for _ in 0..iters {
        std::hint::black_box(backend.gemm_int8_batch(&a_all, &b_all, dim, batch));
    }
    let gemm = t.elapsed().as_secs_f64() / iters as f64 * 1e6;

    // Output hashing.
    let out = backend.gemm_int8_batch(&a_all, &b_all, dim, batch);
    let t = Instant::now();
    for _ in 0..iters {
        for i in 0..batch {
            std::hint::black_box(consensus::hash_i32_output(&out[i * mat..(i + 1) * mat]));
        }
    }
    let hash = t.elapsed().as_secs_f64() / iters as f64 * 1e6;

    println!("per batch ({batch} nonces): gen {gen:.0}us, gemm {gemm:.0}us, hash {hash:.0}us");
    let total = gen + gemm + hash;
    println!(
        "per attempt: {:.1}us -> {:.0} attempts/s",
        total / batch as f64,
        1e6 * batch as f64 / total
    );
}
