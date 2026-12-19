//! In-process vhost-user transport for the CephFS VirtIO-fs device.
//!
//! The queue handling follows virtiofsd 1.10.0 (Apache-2.0 AND BSD-3-Clause).
//! Each VM owns a backend thread; CephFS requests never run on remud's API or
//! vCPU threads.

use crate::cephfs::CephFs;
use std::{
    io,
    path::Path,
    sync::{Arc, Mutex},
    thread,
};
use vhost_legacy::vhost_user::message::{VhostUserProtocolFeatures, VhostUserVirtioFeatures};
use vhost_user_backend::{VhostUserBackend, VhostUserDaemon, VringMutex, VringT};
use virtio_queue::QueueOwnedT;
use virtiofsd::{
    descriptor_utils::{Reader, Writer},
    server::Server,
};
use vm_memory::{GuestAddressSpace, GuestMemoryAtomic, GuestMemoryMmap};
use vmm_sys_util_legacy::{epoll::EventSet, eventfd::EventFd};

const QUEUES: usize = 2;

struct State {
    memory: Option<GuestMemoryAtomic<GuestMemoryMmap>>,
    event_idx: bool,
}

struct Inner<F: virtiofsd::filesystem::FileSystem + Sync> {
    state: Mutex<State>,
    server: Server<F>,
    stop: EventFd,
}

struct Backend<F: virtiofsd::filesystem::FileSystem + Sync>(Arc<Inner<F>>);
impl<F: virtiofsd::filesystem::FileSystem + Sync> Clone for Backend<F> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<F: virtiofsd::filesystem::FileSystem + Send + Sync + 'static> Backend<F> {
    fn process(&self, index: usize, vring: &VringMutex) -> io::Result<bool> {
        let (memory, event_idx) = {
            let state = self.0.state.lock().unwrap();
            (
                state
                    .memory
                    .clone()
                    .ok_or_else(|| io::Error::other("no guest memory"))?,
                state.event_idx,
            )
        };
        let mem = memory.memory();
        let mut ring = vring.get_mut();
        let chains: Vec<_> = ring
            .get_queue_mut()
            .iter(mem.clone())
            .map_err(|e| io::Error::other(format!("VirtIO-fs queue {index}: {e}")))?
            .collect();
        let any = !chains.is_empty();
        for chain in chains {
            let head = chain.head_index();
            let reader = Reader::new(&mem, chain.clone()).map_err(io::Error::other)?;
            let writer = Writer::new(&mem, chain).map_err(io::Error::other)?;
            let len = self
                .0
                .server
                .handle_message(
                    reader,
                    writer,
                    None::<&mut vhost_legacy::vhost_user::Backend>,
                )
                .map_err(io::Error::other)?;
            ring.add_used(head, len.try_into().map_err(io::Error::other)?)
                .map_err(io::Error::other)?;
            if !event_idx || ring.needs_notification().map_err(io::Error::other)? {
                ring.signal_used_queue().map_err(io::Error::other)?;
            }
        }
        Ok(any)
    }
}

impl<F: virtiofsd::filesystem::FileSystem + Send + Sync + 'static> VhostUserBackend for Backend<F> {
    type Bitmap = ();
    type Vring = VringMutex;

    fn num_queues(&self) -> usize {
        QUEUES
    }
    fn max_queue_size(&self) -> usize {
        256
    }
    fn features(&self) -> u64 {
        (1 << 32) | (1 << 28) | (1 << 29) | VhostUserVirtioFeatures::PROTOCOL_FEATURES.bits()
    }
    fn protocol_features(&self) -> VhostUserProtocolFeatures {
        VhostUserProtocolFeatures::MQ
            | VhostUserProtocolFeatures::REPLY_ACK
            | VhostUserProtocolFeatures::CONFIGURE_MEM_SLOTS
    }
    fn set_event_idx(&self, enabled: bool) {
        self.0.state.lock().unwrap().event_idx = enabled;
    }
    fn update_memory(&self, memory: GuestMemoryAtomic<GuestMemoryMmap>) -> io::Result<()> {
        self.0.state.lock().unwrap().memory = Some(memory);
        Ok(())
    }
    fn exit_event(&self, _thread_index: usize) -> Option<EventFd> {
        self.0.stop.try_clone().ok()
    }
    fn handle_event(
        &self,
        event: u16,
        set: EventSet,
        vrings: &[VringMutex],
        _thread: usize,
    ) -> io::Result<()> {
        if set != EventSet::IN || event as usize >= QUEUES {
            return Err(io::Error::other("unexpected VirtIO-fs event"));
        }
        let ring = &vrings[event as usize];
        let event_idx = self.0.state.lock().unwrap().event_idx;
        if event_idx {
            loop {
                ring.disable_notification().map_err(io::Error::other)?;
                self.process(event as usize, ring)?;
                if !ring.enable_notification().map_err(io::Error::other)? {
                    break;
                }
            }
        } else {
            self.process(event as usize, ring)?;
        }
        Ok(())
    }
}

pub struct Worker {
    handle: Option<thread::JoinHandle<()>>,
}

impl Worker {
    pub fn start(socket: &Path) -> anyhow::Result<Self> {
        Self::start_share(socket, "remu-share")
    }

    pub fn start_share(socket: &Path, share: &str) -> anyhow::Result<Self> {
        Self::start_fs(socket, CephFs::connect_share(share)?)
    }

    pub(crate) fn start_fs<F: virtiofsd::filesystem::FileSystem + Send + Sync + 'static>(
        socket: &Path,
        fs: F,
    ) -> anyhow::Result<Self> {
        Self::start_with(socket, move || Ok(fs))
    }

    pub(crate) fn start_with<F, C>(socket: &Path, create: C) -> anyhow::Result<Self>
    where
        F: virtiofsd::filesystem::FileSystem + Send + Sync + 'static,
        C: FnOnce() -> anyhow::Result<F> + Send + 'static,
    {
        let socket = socket.to_owned();
        let (ready, result) = std::sync::mpsc::sync_channel(1);
        let handle = thread::Builder::new()
            .name("remu-virtiofs".into())
            .spawn(move || {
                let daemon = (|| -> anyhow::Result<_> {
                    let fs = create()?;
                    let backend = Backend(Arc::new(Inner {
                        state: Mutex::new(State {
                            memory: None,
                            event_idx: false,
                        }),
                        server: Server::new(fs),
                        stop: EventFd::new(libc::EFD_NONBLOCK)?,
                    }));
                    Ok(VhostUserDaemon::new(
                        "remu-virtiofs-vhost".into(),
                        backend,
                        GuestMemoryAtomic::new(GuestMemoryMmap::new()),
                    )
                    .map_err(|error| anyhow::anyhow!("VirtIO-fs backend init: {error}"))?)
                })();
                match daemon {
                    Ok(mut daemon) => {
                        if ready.send(Ok(())).is_ok()
                            && let Err(error) = daemon.serve(&socket)
                        {
                            eprintln!("VirtIO-fs backend failed: {error}");
                        }
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                    }
                }
            })?;
        if let Err(error) = result.recv().map_err(anyhow::Error::from)? {
            let _ = handle.join();
            return Err(error);
        }
        Ok(Self {
            handle: Some(handle),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // The frontend socket is dropped before this field, ending serve().
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
