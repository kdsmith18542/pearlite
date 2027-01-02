use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/gemm_cuda.cu");
    println!("cargo:rerun-if-env-changed=PEARLITE_CUDA_ARCH");
    println!("cargo:rerun-if-env-changed=PEARLITE_NVCC");
    println!("cargo:rerun-if-env-changed=CUDA_PATH");

    if env::var_os("CARGO_FEATURE_CUDA").is_none() {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let arch = env::var("PEARLITE_CUDA_ARCH").unwrap_or_else(|_| "sm_61".to_string());

    // `PEARLITE_NVCC` pins the compiler instead of taking whichever `nvcc` PATH
    // happens to point at, and its version is recorded in the build so a
    // bit-exactness question can be traced to a toolkit.
    let nvcc = env::var("PEARLITE_NVCC").unwrap_or_else(|_| "nvcc".to_string());
    let version = Command::new(&nvcc)
        .arg("--version")
        .output()
        .unwrap_or_else(|e| {
            panic!(
                "cannot run `{nvcc}` ({e}): the `cuda` feature needs the CUDA toolkit; \
             set PEARLITE_NVCC to the compiler's path"
            )
        });
    let detail = String::from_utf8_lossy(&version.stderr).trim().to_string();
    let detail = if detail.is_empty() {
        version.status.to_string()
    } else {
        detail
    };
    assert!(
        version.status.success(),
        "`{nvcc} --version` failed ({detail}): the `cuda` feature needs a working \
         CUDA toolkit; set PEARLITE_NVCC to the compiler's path"
    );
    let toolkit = String::from_utf8_lossy(&version.stdout)
        .lines()
        .find(|line| line.contains("release"))
        .unwrap_or("version unknown")
        .trim()
        .to_string();
    println!("cargo:rustc-env=PEARLITE_NVCC_VERSION={toolkit}");
    println!("cargo:warning=CUDA GEMM: {nvcc} ({toolkit}), arch {arch}");

    let status = Command::new(&nvcc)
        .args(["-O3", "-std=c++17", "--lib", "-Xcompiler", "-fPIC"])
        // The Rust link has no C++ runtime, so emit no unwind personality.
        .args(["-Xcompiler", "-fno-exceptions"])
        .arg(format!("-arch={arch}"))
        .arg("src/gemm_cuda.cu")
        .arg("-o")
        .arg(out_dir.join("libgemm_cuda.a"))
        .status()
        .unwrap_or_else(|e| panic!("failed to run `{nvcc}`: {e}"));

    assert!(
        status.success(),
        "`{nvcc}` failed to build the CUDA GEMM kernel for {arch}"
    );
    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=gemm_cuda");
    if let Some(dir) = cudart_dir(&nvcc) {
        println!("cargo:rustc-link-search=native={}", dir.display());
    }
    println!("cargo:rustc-link-lib=dylib=cudart");
}

/// The directory holding `libcudart.so` in the toolkit that `nvcc` belongs to,
/// or in `CUDA_PATH` if set. Toolkits installed under their own prefix (such as
/// `/usr/local/cuda`) are not on the linker's default path. `None` leaves the
/// linker to its defaults, which is right for distribution packages.
fn cudart_dir(nvcc: &str) -> Option<PathBuf> {
    let root = match env::var_os("CUDA_PATH") {
        Some(path) => PathBuf::from(path),
        None => {
            let nvcc = Path::new(nvcc);
            let found = if nvcc.components().count() > 1 {
                nvcc.to_path_buf()
            } else {
                env::split_paths(&env::var_os("PATH")?)
                    .map(|dir| dir.join(nvcc))
                    .find(|path| path.is_file())?
            };
            found.canonicalize().ok()?.parent()?.parent()?.to_path_buf()
        }
    };
    ["lib64", "lib"]
        .iter()
        .map(|lib| root.join(lib))
        .find(|dir| dir.join("libcudart.so").exists())
}
