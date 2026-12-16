#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("remu currently targets x86-64 Linux hosts");

pub mod api;
pub mod boot;
pub mod cephfs;
pub mod cephfs_virtio;
pub mod cluster;
pub mod disk;
mod ingress;
pub mod kvm;
pub mod machine;
pub mod memory;
pub mod net;
pub mod rbd;
pub mod server;
pub mod virtio;
pub mod virtiofs;
