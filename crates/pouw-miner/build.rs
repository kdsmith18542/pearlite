use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=src/gemm_cuda.cu");
    println!("cargo:rerun-if-env-changed=PEARLITE_CUDA_ARCH");

    if env::var_os("CARGO_FEATURE_CUDA").is_none() {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let arch = env::var("PEARLITE_CUDA_ARCH").unwrap_or_else(|_| "sm_61".to_string());

    let status = Command::new("nvcc")
        .args(["-O3", "-std=c++17", "--lib", "-Xcompiler", "-fPIC"])
        .arg(format!("-arch={arch}"))
        .arg("src/gemm_cuda.cu")
        .arg("-o")
        .arg(out_dir.join("libgemm_cuda.a"))
        .status()
        .expect("nvcc not found: the `cuda` feature requires the CUDA toolkit");

    assert!(
        status.success(),
        "nvcc failed to build the CUDA GEMM kernel"
    );
    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=gemm_cuda");
    println!("cargo:rustc-link-lib=dylib=cudart");
}
