use std::{env, path::PathBuf, process::Command};

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let workload = "src/disk/container/workload.c";
    println!("cargo:rerun-if-changed={workload}");
    println!("cargo:rerun-if-env-changed=CC");
    let cc = env::var_os("CC").unwrap_or_else(|| "cc".into());
    let status = Command::new(cc)
        .args(["-static", "-Os", "-s", "-Wall", "-Wextra", workload, "-o"])
        .arg(out.join("remu-workload"))
        .status()
        .expect("start C compiler for the embedded container workload launcher");
    assert!(
        status.success(),
        "failed to statically link the container workload launcher"
    );

    let unpack = "src/disk/container/unpack";
    for file in ["main.go", "go.mod", "go.sum"] {
        println!("cargo:rerun-if-changed={unpack}/{file}");
    }
    println!("cargo:rerun-if-env-changed=PATH");
    let path = env::var_os("PATH").unwrap_or_default();
    let go = env::split_paths(&path)
        .map(|dir| dir.join("go"))
        .chain([PathBuf::from("/usr/local/go/bin/go")])
        .find(|path| path.is_file())
        .expect("Go 1.24 or newer is required to build the embedded OCI layer installer")
        .canonicalize()
        .expect("resolve the Go compiler path");
    println!("cargo:rerun-if-changed={}", go.display());
    // The installer runs in the guest, which can have a different CPU from the host.
    for architecture in ["amd64", "arm64"] {
        let output = out.join(format!("remu-oci-unpack-{architecture}"));
        let status = Command::new(&go)
            .current_dir(unpack)
            .env("CGO_ENABLED", "0")
            .env("GOOS", "linux")
            .env("GOARCH", architecture)
            .env("GOAMD64", "v1")
            .env("GOWORK", "off")
            .args([
                "build",
                "-mod=readonly",
                "-trimpath",
                "-buildvcs=false",
                "-ldflags=-s -w",
                "-o",
            ])
            .arg(output)
            .arg(".")
            .status()
            .expect("start Go compiler for the embedded OCI layer installer");
        assert!(
            status.success(),
            "failed to build the embedded {architecture} OCI layer installer"
        );
    }
}
