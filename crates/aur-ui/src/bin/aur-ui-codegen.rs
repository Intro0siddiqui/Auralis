//! Standalone CLI for ahead-of-time `.aui` → `.rs` compilation (usable from `build.rs`).

use std::env;
use std::fs;
use std::process;

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: aur-ui-codegen <input.aui> <output.rs>");
        process::exit(2);
    }
    let input_path = &args[1];
    let output_path = &args[2];

    let src = fs::read_to_string(input_path).unwrap_or_else(|e| {
        eprintln!("failed to read '{input_path}': {e}");
        process::exit(1);
    });

    let rust = aur_ui::codegen::compile_to_rust(&src, input_path).unwrap_or_else(|e| {
        eprintln!("{input_path}: {e}");
        process::exit(1);
    });

    fs::write(output_path, rust).unwrap_or_else(|e| {
        eprintln!("failed to write '{output_path}': {e}");
        process::exit(1);
    });
}
