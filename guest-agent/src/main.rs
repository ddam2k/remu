#[cfg(not(target_os = "linux"))]
compile_error!("remu-guest-agent requires Linux");

mod development;
mod disk;
mod processes;
mod vsock;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

const PORT: u32 = 4050;
const MAX_MESSAGE: usize = 16 * 1024;
const MAX_PROCESS_REPORT: usize = 1024 * 1024;
const PROTOCOL_VERSION: u32 = 1;
const METRICS_IDLE_LIMIT: Duration = Duration::from_secs(12);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    id: String,
    command: Command,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Hello,
    Memory,
    Processes,
    Inspect {
        slot: u8,
    },
    Rescan {
        slot: u8,
        serial: String,
        boot_id: String,
    },
    Remove {
        slot: u8,
        serial: String,
        boot_id: String,
    },
    DevelopmentStart {
        slot: u8,
        serial: String,
        boot_id: String,
        user: String,
        port: u16,
    },
    DevelopmentStatus,
    DevelopmentStop {
        slot: u8,
        serial: String,
        boot_id: String,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum ResponseBody<'a> {
    Memory(processes::Memory),
    Processes(processes::Report<'a>),
    Json(Value),
}

#[derive(Serialize)]
struct Response<'a> {
    id: String,
    ok: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    keep_alive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<ResponseBody<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

fn handle(request: Request, sampler: &mut processes::Sampler) -> Response<'_> {
    let keep_alive = matches!(request.command, Command::Memory | Command::Processes);
    let result = if valid_id(&request.id) {
        execute(request.command, sampler)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid request ID",
        ))
    };
    match result {
        Ok(result) => Response {
            id: request.id,
            ok: true,
            keep_alive,
            result: Some(result),
            error: None,
        },
        Err(error) => Response {
            id: request.id,
            ok: false,
            keep_alive: false,
            result: None,
            error: Some(error.to_string()),
        },
    }
}

fn boot_id() -> io::Result<String> {
    Ok(std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned())
}

fn check_boot_id(expected: &str) -> io::Result<()> {
    if boot_id()? != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "guest boot ID changed",
        ));
    }
    Ok(())
}

fn execute(command: Command, sampler: &mut processes::Sampler) -> io::Result<ResponseBody<'_>> {
    let result = match command {
        Command::Memory => return sampler.memory().map(ResponseBody::Memory),
        Command::Processes => return sampler.collect().map(ResponseBody::Processes),
        Command::Hello => Ok(json!({
            "protocol": PROTOCOL_VERSION,
            "version": env!("CARGO_PKG_VERSION"),
            "architecture": std::env::consts::ARCH,
            "boot_id": boot_id()?,
            "capabilities": ["inspect", "rescan", "remove", "development", "memory", "processes"]
        })),
        Command::Inspect { slot } => Ok(json!(disk::inspect(slot)?)),
        Command::Rescan {
            slot,
            serial,
            boot_id,
        } => {
            check_boot_id(&boot_id)?;
            Ok(json!(disk::rescan(slot, &serial)?))
        }
        Command::Remove {
            slot,
            serial,
            boot_id,
        } => {
            check_boot_id(&boot_id)?;
            disk::remove(slot, &serial)?;
            Ok(json!({ "removed": true }))
        }
        Command::DevelopmentStart {
            slot,
            serial,
            boot_id,
            user,
            port,
        } => {
            check_boot_id(&boot_id)?;
            development::start(slot, &serial, &user, port)
        }
        Command::DevelopmentStatus => development::status(),
        Command::DevelopmentStop {
            slot,
            serial,
            boot_id,
        } => {
            check_boot_id(&boot_id)?;
            development::stop(slot, &serial)
        }
    }?;
    Ok(ResponseBody::Json(result))
}

fn serve_connection(
    stream: &mut (impl Read + Write),
    sampler: &mut processes::Sampler,
) -> io::Result<bool> {
    // Read one frame per wakeup so a persistent client cannot block controls.
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid message length",
        ));
    }
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload)?;
    let mut limit = MAX_MESSAGE;
    let response = match serde_json::from_slice::<Request>(&payload) {
        Ok(request) => {
            if matches!(request.command, Command::Processes) {
                limit = MAX_PROCESS_REPORT;
            }
            handle(request, sampler)
        }
        Err(error) => Response {
            id: String::new(),
            ok: false,
            keep_alive: false,
            result: None,
            error: Some(error.to_string()),
        },
    };
    let mut bytes = vec![0; 4];
    serde_json::to_writer(&mut bytes, &response)?;
    let length = bytes.len() - 4;
    if length > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "response too large",
        ));
    }
    bytes[..4].copy_from_slice(&(length as u32).to_be_bytes());
    stream.write_all(&bytes)?;
    stream.flush()?;
    Ok(response.keep_alive)
}

fn serve(listener: vsock::Listener) -> io::Result<()> {
    let mut sampler = processes::Sampler::default();
    let mut metrics: Option<(std::fs::File, Instant)> = None;
    loop {
        let refresh_at = sampler.next_refresh();
        let mut deadline = refresh_at;
        if let Some((_, expires)) = &metrics {
            deadline = deadline.min(*expires);
        }
        let ready = listener.wait_until(deadline, metrics.as_ref().map(|(file, _)| file));
        let mut connection = match ready {
            Ok(vsock::Ready::Timer) => {
                let now = Instant::now();
                if metrics.as_ref().is_some_and(|(_, expires)| now >= *expires) {
                    metrics = None;
                }
                if now >= refresh_at
                    && let Err(error) = sampler.refresh_due(now)
                {
                    eprintln!("guest agent process refresh: {error}");
                }
                continue;
            }
            Ok(vsock::Ready::Metrics) => metrics.take().unwrap().0,
            Ok(vsock::Ready::Listener) => match listener.accept_host() {
                Ok(file) => file,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            },
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        match serve_connection(&mut connection, &mut sampler) {
            Ok(true) => metrics = Some((connection, Instant::now() + METRICS_IDLE_LIMIT)),
            Ok(false) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {}
            Err(error) => eprintln!("guest agent request: {error}"),
        }
    }
}

fn run() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    match (args.next().as_deref(), args.next()) {
        (Some("--version"), None) => {
            println!("remu-guest-agent {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        (Some("serve"), None) => {
            if unsafe { libc::geteuid() } != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "serve requires root",
                ));
            }
            let listener = vsock::Listener::bind(PORT)?;
            eprintln!("remu-guest-agent listening on vsock port {PORT}");
            serve(listener)
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: remu-guest-agent serve | --version",
        )),
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Stream {
        input: io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for Stream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.input.read(buf)
        }
    }

    impl Write for Stream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn exchange(message: &[u8]) -> Value {
        exchange_with(message, &mut processes::Sampler::default())
    }

    fn exchange_with(message: &[u8], sampler: &mut processes::Sampler) -> Value {
        let mut framed = (message.len() as u32).to_be_bytes().to_vec();
        framed.extend(message);
        let mut stream = Stream {
            input: io::Cursor::new(framed),
            output: Vec::new(),
        };
        serve_connection(&mut stream, sampler).unwrap();
        assert_eq!(
            u32::from_be_bytes(stream.output[..4].try_into().unwrap()) as usize,
            stream.output.len() - 4
        );
        serde_json::from_slice(&stream.output[4..]).unwrap()
    }

    #[test]
    fn statistics_keep_the_connection_open_but_control_requests_do_not() {
        let mut input = Vec::new();
        for kind in ["memory", "processes", "hello"] {
            let frame = serde_json::to_vec(&json!({"id":kind,"command":{"type":kind}})).unwrap();
            input.extend_from_slice(&(frame.len() as u32).to_be_bytes());
            input.extend_from_slice(&frame);
        }
        let mut stream = Stream {
            input: io::Cursor::new(input),
            output: Vec::new(),
        };
        let mut sampler = processes::Sampler::default();
        for kind in ["memory", "processes", "hello"] {
            let keep_alive = serve_connection(&mut stream, &mut sampler).unwrap();
            let length = u32::from_be_bytes(stream.output[..4].try_into().unwrap()) as usize;
            assert_eq!(stream.output.len(), length + 4);
            let reply: Value = serde_json::from_slice(&stream.output[4..]).unwrap();
            assert_eq!(reply["id"], kind);
            assert_eq!(reply["ok"], true);
            assert_eq!(keep_alive, kind != "hello");
            assert_eq!(reply["keep_alive"] == true, keep_alive);
            stream.output.clear();
        }
    }

    #[test]
    fn metrics_responses_keep_the_wire_format() {
        let mut sampler = processes::Sampler::default();
        let memory = exchange_with(br#"{"id":"mem","command":{"type":"memory"}}"#, &mut sampler);
        assert_eq!(memory["id"], "mem");
        assert_eq!(memory["ok"], true);
        assert!(memory["result"]["total_bytes"].as_u64().unwrap() > 0);
        assert!(memory["result"]["used_bytes"].is_u64());

        let report = exchange_with(
            br#"{"id":"ps","command":{"type":"processes"}}"#,
            &mut sampler,
        );
        assert_eq!(report["id"], "ps");
        assert_eq!(report["ok"], true);
        let result = &report["result"];
        assert_eq!(result["memory"], memory["result"]);
        assert!(result["total"].as_u64().unwrap() > 0);
        let process = &result["processes"][0];
        assert!(process["pid"].is_u64());
        assert!(process["name"].is_string());
        assert!(process["state"].is_string());
        assert!(process["cpu_percent"].is_null());
        assert!(process["rss_bytes"].is_u64());
    }

    #[test]
    fn hello_reports_protocol_and_boot_id() {
        let result = exchange(br#"{"id":"req-1","command":{"type":"hello"}}"#);
        assert_eq!(result["id"], "req-1");
        assert_eq!(result["result"]["protocol"], 1);
        assert!(
            result["result"]["boot_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );
    }

    #[test]
    fn rejects_unknown_commands_and_slots() {
        assert_eq!(
            exchange(br#"{"id":"req","command":{"type":"exec","script":"id"}}"#)["ok"],
            false
        );
        let request = json!({
            "id": "req", "command": {"type":"remove","slot":4,"serial":"abc","boot_id":boot_id().unwrap()}
        });
        assert_eq!(
            exchange(&serde_json::to_vec(&request).unwrap())["ok"],
            false
        );
        assert_eq!(
            exchange(br#"{"id":"req","command":{"type":"hello"},"extra":true}"#)["ok"],
            false
        );
    }

    #[test]
    fn rejects_mutating_requests_from_previous_guest_boot() {
        let request = exchange(
            br#"{"id":"req","command":{"type":"rescan","slot":13,"serial":"abc","boot_id":"old"}}"#,
        );
        assert_eq!(request["ok"], false);
        assert_eq!(request["error"], "guest boot ID changed");
    }

    #[test]
    fn rejects_oversized_or_incomplete_frames() {
        let oversized = ((MAX_MESSAGE + 1) as u32).to_be_bytes().to_vec();
        for input in [oversized, vec![0, 0, 0, 10, b'{']] {
            let mut stream = Stream {
                input: io::Cursor::new(input),
                output: Vec::new(),
            };
            assert!(serve_connection(&mut stream, &mut processes::Sampler::default()).is_err());
            assert!(stream.output.is_empty());
        }
    }
}
