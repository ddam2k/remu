use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

pub const NAME: &str = "remu-share";
pub const MOUNT: &str = "/var/lib/remu/cephfs/remu-share";
pub const SOCKET: &str = "/run/remu-diod/9p.sock";
pub const MAX_PDU: usize = 1024 * 1024;

pub struct Share(UnixStream);

impl Share {
    pub fn available() -> Result<()> {
        let mounts = fs::read_to_string("/proc/self/mountinfo")?;
        ensure!(
            mounts.lines().any(|line| {
                let Some((location, fs)) = line.split_once(" - ") else {
                    return false;
                };
                location.split_whitespace().nth(4) == Some(MOUNT)
                    && fs.split_whitespace().next() == Some("ceph")
            }),
            "CephFS is not mounted at {MOUNT}"
        );
        ensure!(
            Path::new(SOCKET).exists(),
            "shared folder socket is unavailable"
        );
        Ok(())
    }

    pub fn open() -> Result<Self> {
        Self::available()?;
        let stream = UnixStream::connect(SOCKET).context("connect shared folder server")?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        Ok(Self(stream))
    }

    pub fn request(&mut self, request: &[u8]) -> Result<Vec<u8>> {
        ensure!(
            request.len() >= 7
                && request.len() <= MAX_PDU
                && u32::from_le_bytes(request[..4].try_into().unwrap()) as usize == request.len(),
            "invalid 9P request"
        );
        self.0.write_all(request)?;
        let mut header = [0; 4];
        self.0.read_exact(&mut header)?;
        let length = u32::from_le_bytes(header) as usize;
        ensure!(
            (7..=MAX_PDU).contains(&length),
            "invalid 9P response length"
        );
        let mut reply = vec![0; length];
        reply[..4].copy_from_slice(&header);
        self.0.read_exact(&mut reply[4..])?;
        Ok(reply)
    }
}
