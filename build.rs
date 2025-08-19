
use std::{env, path::Path};

fn main() {
    // Compute ../../programs/nodefi_vault/target/deploy from the test crate dir
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let deploy_dir = Path::new(&manifest_dir).join("../../programs/nodefi_vault/target/deploy");
    // Pass the path as env to the test binary at runtime
    println!("cargo:rustc-env=BPF_OUT_DIR={}", deploy_dir.display());
    println!("cargo:rustc-env=SBF_OUT_DIR={}", deploy_dir.display());
}
