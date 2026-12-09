use std::{
    net::TcpStream,
    sync::{Arc, Mutex},
};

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
    pub(crate) stream: TcpStream,
    pub(crate) port: u16,
    pub(crate) claim: Claim,
}

impl RoutedTcp {
    pub(crate) fn new(stream: TcpStream, port: u16) -> (Self, Receipt) {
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
