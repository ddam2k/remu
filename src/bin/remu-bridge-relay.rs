use std::{
    env,
    io::{self, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream},
    thread,
    time::Duration,
};

fn main() -> io::Result<()> {
    let mut args = env::args().skip(1);
    let address = args
        .next()
        .filter(|arg| arg == "-bridge-stdio")
        .and_then(|_| args.next())
        .filter(|_| args.next().is_none())
        .and_then(|arg| arg.parse::<SocketAddr>().ok())
        .filter(|address| address.ip() == Ipv4Addr::LOCALHOST && address.port() != 0)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "usage: remu-bridge-relay -bridge-stdio 127.0.0.1:port",
            )
        })?;
    let mut conn = TcpStream::connect_timeout(&address, Duration::from_secs(5))?;
    conn.set_nodelay(true)?;
    let mut writer = conn.try_clone()?;
    thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut writer);
        let _ = writer.shutdown(Shutdown::Write);
    });
    let mut output = io::stdout().lock();
    let mut packet = [0; 8192];
    loop {
        let count = conn.read(&mut packet)?;
        if count == 0 {
            return Ok(());
        }
        output.write_all(&packet[..count])?;
        output.flush()?;
    }
}
