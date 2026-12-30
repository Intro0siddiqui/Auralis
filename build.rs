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

    if std::env::var("CARGO_FEATURE_LINK_ZGRAPHICS").is_ok() {
        configure_zgraphics_link();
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

fn configure_zgraphics_link() {
    use std::path::PathBuf;

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let target = std::env::var("TARGET").unwrap_or_default();

    println!("cargo:rerun-if-env-changed=ZGRAPHICS_LIB_DIR");
    println!("cargo:rerun-if-env-changed=ZGRAPHICS_SHADER_DIR");

    let mut lib_candidates: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = std::env::var("ZGRAPHICS_LIB_DIR") {
        lib_candidates.push(PathBuf::from(dir));
    }
    lib_candidates.push(manifest_dir.join("vendor/z-graphics/lib"));
    lib_candidates.push(manifest_dir.join("../z-graphics/zig-out/lib"));

    let found_lib_dir = lib_candidates.into_iter().find(|dir| {
        dir.join("libzgraphics.a").exists()
            || dir.join("libz-graphics.a").exists()
            || dir.join("libzgraphics.so").exists()
            || dir.join("libz-graphics.so").exists()
            || dir.join("libzgraphics.dylib").exists()
            || dir.join("libz-graphics.dylib").exists()
            || dir.join("zgraphics.lib").exists()
            || dir.join("z-graphics.lib").exists()
    });

    if let Some(lib_dir) = found_lib_dir {
        println!("cargo:rustc-link-search=native={}", lib_dir.display());
        println!("cargo:rustc-link-lib=z-graphics");
        if target.contains("android") {
            println!("cargo:rustc-link-lib=vulkan");
            println!("cargo:rustc-link-lib=android");
            println!("cargo:rustc-link-lib=log");
        } else if target.contains("linux") {
            println!("cargo:rustc-link-lib=vulkan");
            println!("cargo:rustc-link-lib=wayland-client");
            println!("cargo:rustc-link-lib=xkbcommon");
        } else if target.contains("windows") {
            println!("cargo:rustc-link-lib=user32");
            println!("cargo:rustc-link-lib=gdi32");
        } else if target.contains("apple") {
            println!("cargo:rustc-link-lib=framework=Metal");
            println!("cargo:rustc-link-lib=framework=QuartzCore");
            println!("cargo:rustc-link-lib=framework=AppKit");
        }
    } else {
        println!(
            "cargo:warning=link-zgraphics enabled but libzgraphics was not found; build z-graphics (`zig build`) or set ZGRAPHICS_LIB_DIR to link the native window backend"
        );
    }

    let mut shader_candidates: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = std::env::var("ZGRAPHICS_SHADER_DIR") {
        shader_candidates.push(PathBuf::from(dir));
    }
    shader_candidates.push(manifest_dir.join("shaders"));
    shader_candidates.push(manifest_dir.join("vendor/z-graphics/shaders"));
    shader_candidates.push(manifest_dir.join("../z-graphics/shaders"));

    for dir in shader_candidates {
        let vert = dir.join("ui_sdf.vert.spv");
        let frag = dir.join("ui_sdf.frag.spv");
        if vert.exists() && frag.exists() {
            println!("cargo:rerun-if-changed={}", vert.display());
            println!("cargo:rerun-if-changed={}", frag.display());
            println!("cargo:rustc-env=AURALIS_UI_VERT_SPV={}", vert.display());
            println!("cargo:rustc-env=AURALIS_UI_FRAG_SPV={}", frag.display());
            break;
        }
    }
}
