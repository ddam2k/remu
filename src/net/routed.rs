use std::{
    io::{self, Read, Write},
    net::{Shutdown, TcpStream},
    os::unix::net::UnixStream,
    sync::{Arc, Mutex},
};

pub(crate) enum ProxyStream {
    Tcp(TcpStream),
    Local(UnixStream),
}

impl ProxyStream {
    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Tcp(stream) => stream.try_clone().map(Self::Tcp),
            Self::Local(stream) => stream.try_clone().map(Self::Local),
        }
    }

    pub(super) fn shutdown_write(&self) -> io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.shutdown(Shutdown::Write),
            Self::Local(stream) => stream.shutdown(Shutdown::Write),
        }
    }

    pub(super) fn nodelay(&self) {
        if let Self::Tcp(stream) = self {
            let _ = stream.set_nodelay(true);
        }
    }
}

impl Read for ProxyStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.read(buffer),
            Self::Local(stream) => stream.read(buffer),
        }
    }
}

impl Write for ProxyStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.write(buffer),
            Self::Local(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.flush(),
            Self::Local(stream) => stream.flush(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Delivery {
    Connecting,
    Connected,
    Closed,
    Retry,
    Cancelled,
}

pub(crate) struct Receipt(Arc<Mutex<Delivery>>);

impl Receipt {
    pub(crate) fn state(&self) -> Delivery {
        *self.0.lock().unwrap()
    }

    pub(crate) fn cancel_pending(&self) -> Delivery {
        let mut state = self.0.lock().unwrap();
        if *state == Delivery::Connecting {
            *state = Delivery::Cancelled;
        }
        *state
    }
}

pub(crate) struct Claim {
    receipt: Arc<Mutex<Delivery>>,
    established: bool,
}

impl Claim {
    pub(crate) fn established(&self) -> bool {
        self.established
    }

    pub(crate) fn cancelled(&self) -> bool {
        *self.receipt.lock().unwrap() == Delivery::Cancelled
    }

    pub(crate) fn confirm(&mut self) -> bool {
        let mut state = self.receipt.lock().unwrap();
        if *state != Delivery::Connecting {
            return false;
        }
        *state = Delivery::Connected;
        self.established = true;
        true
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut state = self.receipt.lock().unwrap();
        match *state {
            Delivery::Connecting => *state = Delivery::Retry,
            Delivery::Connected => *state = Delivery::Closed,
            _ => {}
        }
    }
}

pub(crate) struct RoutedTcp {
    pub(crate) stream: ProxyStream,
    pub(crate) port: u16,
    pub(crate) claim: Claim,
}

impl RoutedTcp {
    pub(crate) fn new(stream: ProxyStream, port: u16) -> (Self, Receipt) {
        let receipt = Arc::new(Mutex::new(Delivery::Connecting));
        (
            Self {
                stream,
                port,
                claim: Claim {
                    receipt: receipt.clone(),
                    established: false,
                },
            },
            Receipt(receipt),
        )
    }
}
