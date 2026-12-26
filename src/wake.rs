use std::{io, os::fd::AsRawFd, time::Duration};
use vmm_sys_util::eventfd::EventFd;

/// A notification remains readable if it arrives between checking work and waiting.
pub(crate) struct Wake(EventFd);

impl Wake {
    pub(crate) fn new() -> io::Result<Self> {
        EventFd::new(libc::EFD_CLOEXEC | libc::EFD_NONBLOCK).map(Self)
    }

    pub(crate) fn notify(&self) {
        // EAGAIN means the counter is already readable.
        let _ = self.0.write(1);
    }

    pub(crate) fn wait(
        &self,
        descriptors: &mut Vec<libc::pollfd>,
        timeout: Option<Duration>,
    ) -> io::Result<bool> {
        let wake = descriptors.len();
        descriptors.push(readable(&self.0));
        let timeout = timeout.map(|duration| libc::timespec {
            tv_sec: duration.as_secs() as libc::time_t,
            tv_nsec: duration.subsec_nanos() as libc::c_long,
        });
        let result = unsafe {
            libc::ppoll(
                descriptors.as_mut_ptr(),
                descriptors.len() as libc::nfds_t,
                timeout.as_ref().map_or(std::ptr::null(), std::ptr::from_ref),
                std::ptr::null(),
            )
        };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        let notified = result > 0 && descriptors[wake].revents & libc::POLLIN != 0;
        if notified {
            self.0.read()?;
        }
        descriptors.clear();
        Ok(notified)
    }
}

pub(crate) fn readable(fd: &impl AsRawFd) -> libc::pollfd {
    libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }
}
