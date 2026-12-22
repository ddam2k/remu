use std::fs::File;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const HOST_CID: u32 = 2;
const ANY_CID: u32 = u32::MAX;

pub struct Listener(OwnedFd);

impl Listener {
    pub fn bind(port: u32) -> io::Result<Self> {
        let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut address: libc::sockaddr_vm = unsafe { zeroed() };
        address.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        address.svm_cid = ANY_CID;
        address.svm_port = port;
        let size = size_of::<libc::sockaddr_vm>() as libc::socklen_t;
        if unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&address as *const libc::sockaddr_vm).cast(),
                size,
            )
        } < 0
            || unsafe { libc::listen(fd.as_raw_fd(), 8) } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(fd))
    }

    pub fn accept_host(&self) -> io::Result<File> {
        let mut address: libc::sockaddr_vm = unsafe { zeroed() };
        let mut size = size_of::<libc::sockaddr_vm>() as libc::socklen_t;
        let fd = unsafe {
            libc::accept4(
                self.0.as_raw_fd(),
                (&mut address as *mut libc::sockaddr_vm).cast(),
                &mut size,
                libc::SOCK_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if address.svm_family != libc::AF_VSOCK as libc::sa_family_t || address.svm_cid != HOST_CID
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "only host CID may connect",
            ));
        }
        let timeout = libc::timeval {
            tv_sec: 5,
            tv_usec: 0,
        };
        for option in [libc::SO_RCVTIMEO, libc::SO_SNDTIMEO] {
            if unsafe {
                libc::setsockopt(
                    fd.as_raw_fd(),
                    libc::SOL_SOCKET,
                    option,
                    (&timeout as *const libc::timeval).cast(),
                    size_of::<libc::timeval>() as libc::socklen_t,
                )
            } < 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(File::from(fd))
    }
}
