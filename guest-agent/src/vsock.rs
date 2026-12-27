use std::fs::File;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Instant;

const HOST_CID: u32 = 2;
const ANY_CID: u32 = u32::MAX;

pub struct Listener(OwnedFd);

pub enum Ready {
    Listener,
    Metrics,
    Timer,
}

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

    pub fn wait_until(&self, deadline: Instant, metrics: Option<&File>) -> io::Result<Ready> {
        let mut sockets = [
            libc::pollfd {
                fd: self.0.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: metrics.map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return Ok(Ready::Timer);
        }
        let millis = timeout.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
        let ready = unsafe { libc::poll(sockets.as_mut_ptr(), sockets.len() as _, millis) };
        if ready < 0 {
            return Err(io::Error::last_os_error());
        }
        if sockets[0].revents != 0 {
            return Ok(Ready::Listener);
        }
        if sockets[1].revents != 0 {
            return Ok(Ready::Metrics);
        }
        Ok(Ready::Timer)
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
