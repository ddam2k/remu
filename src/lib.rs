#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
compile_error!("remu requires x86-64 or ARM64 Linux");

pub mod api;
#[cfg(any(target_arch = "aarch64", test))]
mod arm64_boot;
pub mod boot;
pub mod cephfs;
pub mod cephfs_virtio;
pub mod cluster;
mod cpu_usage;
pub mod disk;
mod dxg;
mod file_transfer;
mod volume_files;
mod ingress;
#[cfg(target_arch = "x86_64")]
pub mod kvm;
pub mod machine;
pub mod memory;
pub mod net;
pub mod rbd;
pub mod server;
pub mod virtio;
pub mod virtiofs;
mod vsock;
mod wake;
pub mod gpu;
