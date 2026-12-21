//! DXG uses a process (TGID) namespace for adapter and allocation handles.
//! A KVM VM, however, must register GPU fence pages in the same address
//! space in which the DXG driver mapped them.
//!
//! Each DXG VM therefore gets a Linux CLONE_VM helper with its own TGID
//! and descriptor table. The helper shares the VMM address space, not
//! the DXG process namespace. It runs raw system calls only: it is not
//! a pthread and must never use libc TLS, allocation or Rust unwinding.
use anyhow::Result;

#[cfg(target_arch = "x86_64")]
mod linux {
    use super::*;
    use anyhow::Context;
    use std::{
        io::{Read, Write},
        os::{fd::AsRawFd, unix::net::UnixStream},
    };

    const STACK_SIZE: usize = 256 * 1024;
    const RESET: u64 = 1;
    const IOCTL: u64 = 2;
    const CHILD_SOCKET: usize = 3;

    pub(super) struct Stack {
        address: *mut libc::c_void,
    }

    // The allocation belongs to the Worker, which joins the helper before
    // unmapping its stack. Moving the owner between VMM threads is safe.
    unsafe impl Send for Stack {}

    impl Stack {
        fn new() -> Result<Self> {
            let address = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    STACK_SIZE,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK,
                    -1,
                    0,
                )
            };
            if address == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error()).context("allocate DXG worker stack");
            }
            let stack = Self { address };
            if unsafe { libc::mprotect(address, 4096, libc::PROT_NONE) } != 0 {
                return Err(std::io::Error::last_os_error()).context("guard DXG worker stack");
            }
            Ok(stack)
        }

        fn top(&self) -> *mut libc::c_void {
            unsafe { self.address.cast::<u8>().add(STACK_SIZE).cast() }
        }
    }

    impl Drop for Stack {
        fn drop(&mut self) {
            unsafe { libc::munmap(self.address, STACK_SIZE) };
        }
    }

    #[repr(C)]
    struct ChildArgs {
        socket: usize,
        parent: usize,
    }

    pub(crate) struct Worker {
        socket: Option<UnixStream>,
        pid: libc::pid_t,
        _stack: Stack,
    }

    impl Worker {
        pub(crate) fn open() -> Result<Self> {
            let (parent, child) = UnixStream::pair().context("create DXG worker channel")?;
            let stack = Stack::new()?;
            let mut args = Box::new(ChildArgs {
                socket: child.as_raw_fd() as usize,
                parent: std::process::id() as usize,
            });
            // Separate process identity with a shared mm is required for
            // Windows DXG handles and KVM userspace memory slots.
            let pid = unsafe {
                libc::clone(
                    child_main,
                    stack.top(),
                    libc::CLONE_VM | libc::SIGCHLD,
                    (&mut *args as *mut ChildArgs).cast(),
                )
            };
            if pid < 0 {
                return Err(std::io::Error::last_os_error()).context("start DXG worker process");
            }
            drop(child);
            let mut worker = Self {
                socket: Some(parent),
                pid,
                _stack: stack,
            };
            // The child consumes ChildArgs before sending this reply.
            // Keep its storage alive until that point.
            let ready = worker.receive();
            match ready {
                Ok(0) => Ok(worker),
                Ok(status) => {
                    let error = std::io::Error::from_raw_os_error((-status) as i32);
                    worker.abort();
                    Err(error).context("open DXG worker device")
                }
                Err(error) => {
                    worker.abort();
                    Err(error).context("initialize DXG worker")
                }
            }
        }

        pub(crate) fn ioctl(&mut self, command: u32, address: *mut u8) -> std::io::Result<i32> {
            // The ioctl argument and all marshalled pointers are in the
            // shared address space; the caller keeps them valid until reply.
            self.call([IOCTL, command as u64, address as u64])
        }

        pub(crate) fn reset(&mut self) -> std::io::Result<i32> {
            self.call([RESET, 0, 0])
        }

        fn call(&mut self, words: [u64; 3]) -> std::io::Result<i32> {
            if self.socket.is_none() {
                return Err(std::io::Error::from_raw_os_error(libc::EIO));
            }
            let mut bytes = [0; 24];
            for (word, destination) in words.into_iter().zip(bytes.chunks_exact_mut(8)) {
                destination.copy_from_slice(&word.to_ne_bytes());
            }
            self.socket.as_mut().unwrap().write_all(&bytes)?;
            let status = self.receive()?;
            i32::try_from(status).map_err(|_| std::io::Error::from_raw_os_error(libc::EIO))
        }

        fn receive(&mut self) -> std::io::Result<i64> {
            let mut bytes = [0; 8];
            self.socket.as_mut().unwrap().read_exact(&mut bytes)?;
            Ok(i64::from_ne_bytes(bytes))
        }

        pub(crate) fn abort(&mut self) {
            self.socket.take();
            if self.pid > 0 {
                unsafe { libc::kill(self.pid, libc::SIGKILL) };
                self.reap();
            }
        }

        fn reap(&mut self) {
            if self.pid <= 0 {
                return;
            }
            let pid = self.pid;
            loop {
                if unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) } >= 0 {
                    break;
                }
                if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    break;
                }
            }
            self.pid = 0;
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            // EOF ends the raw helper loop. Wait before releasing its
            // stack and before any remaining shared mappings disappear.
            self.socket.take();
            self.reap();
        }
    }

    // Child-side code below must not call libc or access thread-local
    // storage. A CLONE_VM process does not have a new pthread TLS block.
    #[inline(always)]
    unsafe fn syscall4(number: libc::c_long, a: usize, b: usize, c: usize, d: usize) -> i64 {
        let result: i64;
        unsafe {
            core::arch::asm!(
                "syscall",
                inlateout("rax") number => result,
                in("rdi") a,
                in("rsi") b,
                in("rdx") c,
                in("r10") d,
                in("r8") 0usize,
                in("r9") 0usize,
                lateout("rcx") _,
                lateout("r11") _,
                options(nostack),
            )
        };
        result
    }

    #[inline(always)]
    unsafe fn transfer(number: libc::c_long, address: *mut u8, length: usize) -> bool {
        let mut done = 0;
        while done < length {
            let count = unsafe {
                syscall4(
                    number,
                    CHILD_SOCKET,
                    address.add(done) as usize,
                    length - done,
                    0,
                )
            };
            if count == -libc::EINTR as i64 {
                continue;
            }
            if count <= 0 || count as usize > length - done {
                return false;
            }
            done += count as usize;
        }
        true
    }

    #[inline(always)]
    unsafe fn open_dxg() -> i64 {
        unsafe {
            syscall4(
                libc::SYS_openat,
                libc::AT_FDCWD as usize,
                c"/dev/dxg".as_ptr() as usize,
                (libc::O_RDONLY | libc::O_CLOEXEC) as usize,
                0,
            )
        }
    }

    extern "C" fn child_main(raw: *mut libc::c_void) -> libc::c_int {
        // This is a separate thread group. The memory is shared, but the
        // file descriptor table is copied and can be safely pruned.
        let args = unsafe { std::ptr::read(raw.cast::<ChildArgs>()) };
        unsafe {
            let blocked = u64::MAX;
            if syscall4(
                libc::SYS_rt_sigprocmask,
                libc::SIG_SETMASK as usize,
                &blocked as *const u64 as usize,
                0,
                8,
            ) < 0
            {
                return 1;
            }
            syscall4(
                libc::SYS_prctl,
                libc::PR_SET_NAME as usize,
                c"remu-dxg".as_ptr() as usize,
                0,
                0,
            );
            if syscall4(
                libc::SYS_prctl,
                libc::PR_SET_PDEATHSIG as usize,
                libc::SIGKILL as usize,
                0,
                0,
            ) < 0
                || syscall4(libc::SYS_getppid, 0, 0, 0, 0) != args.parent as i64
            {
                return 1;
            }
            if args.socket != CHILD_SOCKET
                && syscall4(libc::SYS_dup3, args.socket, CHILD_SOCKET, 0, 0) < 0
            {
                return 1;
            }
            if syscall4(libc::SYS_close_range, 0, 2, 0, 0) < 0
                || syscall4(libc::SYS_close_range, 4, u32::MAX as usize, 0, 0) < 0
            {
                return 1;
            }
            let mut fd = open_dxg();
            let mut status = if fd < 0 { fd } else { 0 };
            if !transfer(libc::SYS_write, (&mut status as *mut i64).cast(), 8) || fd < 0 {
                return 1;
            }
            loop {
                let mut words = [0u64; 3];
                if !transfer(libc::SYS_read, words.as_mut_ptr().cast(), 24) {
                    break;
                }
                status = match words[0] {
                    RESET => {
                        if fd >= 0 {
                            syscall4(libc::SYS_close, fd as usize, 0, 0, 0);
                            fd = -1;
                        }
                        0
                    }
                    IOCTL => {
                        if fd < 0 {
                            fd = open_dxg();
                        }
                        if fd < 0 {
                            fd
                        } else {
                            syscall4(
                                libc::SYS_ioctl,
                                fd as usize,
                                words[1] as usize,
                                words[2] as usize,
                                0,
                            )
                        }
                    }
                    _ => -libc::EINVAL as i64,
                };
                if !transfer(libc::SYS_write, (&mut status as *mut i64).cast(), 8) {
                    break;
                }
            }
            if fd >= 0 {
                syscall4(libc::SYS_close, fd as usize, 0, 0, 0);
            }
        }
        0
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) use linux::Worker;

#[cfg(not(target_arch = "x86_64"))]
pub(crate) struct Worker;

#[cfg(not(target_arch = "x86_64"))]
impl Worker {
    pub(crate) fn open() -> Result<Self> {
        anyhow::bail!("DXG worker requires x86-64")
    }

    pub(crate) fn ioctl(&mut self, _command: u32, _address: *mut u8) -> std::io::Result<i32> {
        Err(std::io::Error::from_raw_os_error(libc::ENOSYS))
    }

    pub(crate) fn reset(&mut self) -> std::io::Result<i32> {
        Err(std::io::Error::from_raw_os_error(libc::ENOSYS))
    }

    pub(crate) fn abort(&mut self) {}
}
