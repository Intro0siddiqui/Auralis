use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let embed_dir = manifest_dir.join("embed");
    println!("cargo:rustc-link-search=native={}", embed_dir.display());
    println!("cargo:rustc-link-lib=static=auralis_qjs");
    println!("cargo:rustc-link-lib=m");
    println!("cargo:rustc-link-lib=pthread");
    println!("cargo:rerun-if-changed={}", embed_dir.join("libauralis_qjs.a").display());
}
