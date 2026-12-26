fn main() {
    println!("cargo::rustc-check-cfg=cfg(mobile)");
    println!("cargo::rustc-check-cfg=cfg(desktop)");
    if let Ok(target) = std::env::var("TARGET") {
        if target.contains("android") {
            println!("cargo:rustc-link-arg=-Wl,-z,max-page-size=16384");
            println!("cargo:rustc-link-arg=-Wl,-z,common-page-size=16384");

            if let Ok(ndk) =
                std::env::var("NDK_HOME").or_else(|_| std::env::var("ANDROID_NDK_HOME"))
            {
                let arch = if target.starts_with("aarch64") {
                    "aarch64-linux-android"
                } else if target.starts_with("armv7") || target.starts_with("arm") {
                    "arm-linux-androideabi"
                } else if target.starts_with("x86_64") {
                    "x86_64-linux-android"
                } else {
                    "i686-linux-android"
                };

                let host_dirs = [
                    "linux-x86_64",
                    "darwin-x86_64",
                    "darwin-arm64",
                    "windows-x86_64",
                ];
                for host in &host_dirs {
                    for api in (26..=36).rev() {
                        let p = std::path::PathBuf::from(&ndk)
                            .join("toolchains/llvm/prebuilt")
                            .join(host)
                            .join("sysroot/usr/lib")
                            .join(arch)
                            .join(api.to_string());
                        if p.exists() {
                            println!("cargo:rustc-link-search={}", p.display());
                        }
                    }
                }
            }
        }
    }

    if std::env::var("CARGO_FEATURE_QUICKJS_RESOLVER").is_ok() {
        build_quickjs_resolver();
    }

    #[cfg(feature = "tauri-ui")]
    tauri_build::build();
}

fn build_quickjs_resolver() {
    use std::path::PathBuf;
    use std::process::Command;

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let shim_c = manifest_dir.join("src/infrastructure/media/qjs_host_shim.c");
    println!("cargo:rerun-if-changed={}", shim_c.display());
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir
            .join("src/infrastructure/media/qjs_polyfill.mjs")
            .display()
    );

    let amalgam_dir = std::env::var("QUICKJS_AMALGAM_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| manifest_dir.join("vendor/quickjs"));
    let amalgam_c = amalgam_dir.join("quickjs-amalgam.c");
    let amalgam_h = amalgam_dir.join("quickjs.h");
    if !amalgam_c.exists() || !amalgam_h.exists() {
        panic!(
            "quickjs-resolver feature requires quickjs-amalgam.c and quickjs.h in {} (or set QUICKJS_AMALGAM_DIR)",
            amalgam_dir.display()
        );
    }
    println!("cargo:rerun-if-changed={}", amalgam_c.display());
    println!("cargo:rerun-if-changed={}", amalgam_h.display());

    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let ar = std::env::var("AR").unwrap_or_else(|_| "ar".to_string());

    let obj_qjs = out_dir.join("quickjs-amalgam.o");
    let obj_shim = out_dir.join("qjs_host_shim.o");
    let lib_a = out_dir.join("libauralis_qjs.a");

    let status = Command::new(&cc)
        .args([
            "-O2",
            "-fPIC",
            "-D_GNU_SOURCE",
            "-c",
            "-I",
            amalgam_dir.to_str().unwrap(),
            amalgam_c.to_str().unwrap(),
            "-o",
            obj_qjs.to_str().unwrap(),
        ])
        .status()
        .expect("failed to invoke C compiler for quickjs-amalgam.c");
    assert!(status.success(), "quickjs-amalgam.c compilation failed");

    let status = Command::new(&cc)
        .args([
            "-O2",
            "-fPIC",
            "-Wall",
            "-Wextra",
            "-c",
            "-I",
            amalgam_dir.to_str().unwrap(),
            shim_c.to_str().unwrap(),
            "-o",
            obj_shim.to_str().unwrap(),
        ])
        .status()
        .expect("failed to invoke C compiler for qjs_host_shim.c");
    assert!(status.success(), "qjs_host_shim.c compilation failed");

    let status = Command::new(&ar)
        .args([
            "rcs",
            lib_a.to_str().unwrap(),
            obj_qjs.to_str().unwrap(),
            obj_shim.to_str().unwrap(),
        ])
        .status()
        .expect("failed to invoke ar to archive libauralis_qjs.a");
    assert!(status.success(), "archiving libauralis_qjs.a failed");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=auralis_qjs");
    println!("cargo:rustc-link-lib=m");
    println!("cargo:rustc-link-lib=pthread");
}
