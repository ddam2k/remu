use std::{env, path::PathBuf, process::Command};

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let workload = "src/disk/container/workload.c";
    println!("cargo:rerun-if-changed={workload}");
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed=REMU_CROSS_CC");
    let cc = env::var_os("CC").unwrap_or_else(|| "cc".into());
    let compile = |compiler: &std::ffi::OsStr, name: &str| {
        Command::new(compiler)
            .args(["-static", "-Os", "-s", "-Wall", "-Wextra", workload, "-o"])
            .arg(out.join(name))
            .status()
    };
    assert!(
        compile(&cc, "remu-workload")
            .expect("start C compiler")
            .success(),
        "failed to statically link the container workload launcher"
    );
    // Existing foreign-architecture container bases already include their launcher.
    // For a fresh foreign UKI, an optional cross compiler can embed it at build time.
    let cross = out.join("remu-workload-cross");
    if let Some(compiler) = env::var_os("REMU_CROSS_CC") {
        assert!(
            compile(&compiler, "remu-workload-cross")
                .expect("start cross compiler")
                .success(),
            "failed to build the cross-architecture workload launcher"
        );
    } else {
        std::fs::write(cross, []).expect("initialize optional workload launcher");
    }
}
