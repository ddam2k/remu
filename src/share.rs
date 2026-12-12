use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::{Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

pub const NAME: &str = "remu-share";
pub const MOUNT: &str = "/var/lib/remu/cephfs/remu-share";
pub const SOCKET: &str = "/run/remu-diod/9p.sock";
pub const MAX_PDU: usize = 1024 * 1024;

pub enum Reply {
    Packet(Vec<u8>),
    Failed,
}

pub struct Share {
    control: UnixStream,
    requests: mpsc::Sender<Vec<u8>>,
    replies: mpsc::Receiver<Reply>,
    wake: Arc<Mutex<Option<thread::Thread>>>,
    failed: AtomicBool,
}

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
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        let writer = stream.try_clone()?;
        let reader = stream.try_clone()?;
        let (request_tx, request_rx) = mpsc::channel::<Vec<u8>>();
        let (reply_tx, reply_rx) = mpsc::channel();
        let wake = Arc::new(Mutex::new(None::<thread::Thread>));
        let write_wake = Arc::clone(&wake);
        let write_replies = reply_tx.clone();
        thread::Builder::new()
            .name("remu-9p-write".into())
            .spawn(move || {
                let mut writer = writer;
                for request in request_rx {
                    if let Err(error) = writer.write_all(&request) {
                        eprintln!("9P shared folder write failed: {error}");
                        let _ = write_replies.send(Reply::Failed);
                        notify(&write_wake);
                        break;
                    }
                }
            })?;
        thread::Builder::new().name("remu-9p-read".into()).spawn({
            let wake = Arc::clone(&wake);
            move || {
                let mut stream = reader;
                loop {
                    let packet = read_packet(&mut stream);
                    match packet {
                        Ok(packet) => {
                            if reply_tx.send(Reply::Packet(packet)).is_err() {
                                break;
                            }
                            notify(&wake);
                        }
                        Err(error) => {
                            eprintln!("9P shared folder read failed: {error}");
                            let _ = reply_tx.send(Reply::Failed);
                            notify(&wake);
                            break;
                        }
                    }
                }
            }
        })?;
        Ok(Self {
            control: stream,
            requests: request_tx,
            replies: reply_rx,
            wake,
            failed: AtomicBool::new(false),
        })
    }

    pub fn set_waker(&self, worker: thread::Thread) {
        *self.wake.lock().unwrap() = Some(worker);
    }

    pub fn submit(&self, request: Vec<u8>) -> bool {
        !self.failed.load(Ordering::Acquire)
            && request.len() >= 7
            && request.len() <= MAX_PDU
            && u32::from_le_bytes(request[..4].try_into().unwrap()) as usize == request.len()
            && self.requests.send(request).is_ok()
    }

    pub fn fail(&self) {
        self.failed.store(true, Ordering::Release);
        let _ = self.control.shutdown(Shutdown::Both);
    }

    pub fn try_reply(&self) -> Result<Option<Reply>, mpsc::TryRecvError> {
        match self.replies.try_recv() {
            Ok(reply) => Ok(Some(reply)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        let _ = self.control.shutdown(Shutdown::Both);
    }
}

fn read_packet(stream: &mut UnixStream) -> Result<Vec<u8>> {
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let length = u32::from_le_bytes(header) as usize;
    ensure!(
        (7..=MAX_PDU).contains(&length),
        "invalid 9P response length"
    );
    let mut reply = vec![0; length];
    reply[..4].copy_from_slice(&header);
    stream.read_exact(&mut reply[4..])?;
    Ok(reply)
}

fn notify(wake: &Mutex<Option<thread::Thread>>) {
    if let Some(worker) = wake.lock().unwrap().as_ref() {
        worker.unpark();
    }
}
