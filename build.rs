use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/monohub.ico");
    println!("cargo:rerun-if-changed=assets/monohub.rc");

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let res_obj = out_dir.join("monohub_res.o");

    let status = Command::new("windres")
        .args([
            "assets/monohub.rc",
            "-O",
            "coff",
            "-o",
            res_obj.to_str().unwrap(),
        ])
        .status();

    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg={}", res_obj.display());
        }
        other => {
            println!("cargo:warning=windres failed or not found: {:?}", other);
        }
    }
}
