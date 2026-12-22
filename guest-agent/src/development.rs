use crate::disk;
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MOUNT: &str = "/run/remu-development";
static SESSION: Mutex<Option<Session>> = Mutex::new(None);

struct Session {
    slot: u8,
    serial: String,
    port: u16,
    user: String,
    password: String,
    child: Option<Child>,
}

fn error(message: &str) -> io::Error {
    io::Error::other(message)
}

fn account(username: &str) -> io::Result<(u32, u32)> {
    let passwd = fs::read_to_string("/etc/passwd")?;
    for entry in passwd.lines() {
        let fields: Vec<_> = entry.split(':').collect();
        if fields.len() == 7 && fields[0] == username {
            let uid = fields[2]
                .parse()
                .map_err(|_| error("invalid account UID"))?;
            let gid = fields[3]
                .parse()
                .map_err(|_| error("invalid account GID"))?;
            if uid == 0 || gid == 0 {
                return Err(error("development account must be non-root"));
            }
            return Ok((uid, gid));
        }
    }
    Err(error("development account does not exist"))
}

fn password() -> io::Result<String> {
    let mut random = [0u8; 24];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(random.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn prepare_dir(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    if !path.exists() {
        fs::create_dir(path)?;
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(error("development directory must be a real directory"));
    }
    if metadata.uid() == uid && metadata.gid() == gid {
        return Ok(());
    }
    if metadata.uid() != 0 || fs::read_dir(path)?.next().is_some() {
        return Err(error("development directory is owned by another user"));
    }
    let path_c =
        std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).map_err(io::Error::other)?;
    if unsafe { libc::chown(path_c.as_ptr(), uid, gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

fn mount_disk(device: &Path) -> io::Result<()> {
    fs::create_dir_all(MOUNT)?;
    let metadata = fs::symlink_metadata(MOUNT)?;
    if !metadata.is_dir() || metadata.uid() != 0 {
        return Err(error("invalid development mount directory"));
    }
    if fs::read_dir(MOUNT)?.next().is_some() {
        return Err(error("development mount directory is not empty"));
    }
    let source =
        std::ffi::CString::new(device.as_os_str().as_encoded_bytes()).map_err(io::Error::other)?;
    let target = std::ffi::CString::new(MOUNT).unwrap();
    let result = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            c"ext4".as_ptr(),
            libc::MS_NODEV | libc::MS_NOSUID,
            std::ptr::null(),
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn unmount_disk() -> io::Result<()> {
    let target = std::ffi::CString::new(MOUNT).unwrap();
    if unsafe { libc::umount2(target.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn launch(user: &str, port: u16, secret: &str) -> io::Result<Child> {
    let (uid, gid) = account(user)?;
    let root = Path::new(MOUNT);
    let executable = fs::canonicalize(root.join("tools/code-server/bin/code-server"))?;
    if !executable.starts_with(root.join("tools/code-server")) {
        return Err(error("invalid code-server executable"));
    }
    let workspace = root.join("workspace");
    let profile = root.join("profile");
    prepare_dir(&workspace, uid, gid)?;
    prepare_dir(&profile, uid, gid)?;
    for name in ["user-data", "extensions", "config", "cache", "tmp"] {
        prepare_dir(&profile.join(name), uid, gid)?;
    }
    let log = File::create("/run/remu-development.log")?;
    let child = Command::new(executable)
        .arg("--bind-addr")
        .arg(format!("0.0.0.0:{port}"))
        .args(["--auth", "password", "--disable-telemetry"])
        .arg("--user-data-dir")
        .arg(profile.join("user-data"))
        .arg("--extensions-dir")
        .arg(profile.join("extensions"))
        .arg(&workspace)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", &profile)
        .env("USER", user)
        .env("XDG_CONFIG_HOME", profile.join("config"))
        .env("XDG_CACHE_HOME", profile.join("cache"))
        .env("TMPDIR", profile.join("tmp"))
        .env("PASSWORD", secret)
        .uid(uid)
        .gid(gid)
        .process_group(0)
        .current_dir(&workspace)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()?;
    Ok(child)
}

fn healthy(port: u16) -> bool {
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let Ok(mut socket) = TcpStream::connect_timeout(&address.into(), Duration::from_millis(250))
    else {
        return false;
    };
    let _ = socket.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = socket.set_write_timeout(Some(Duration::from_millis(250)));
    if socket
        .write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut response = [0; 128];
    socket.read(&mut response).is_ok_and(|size| {
        response[..size].starts_with(b"HTTP/1.1 200")
            || response[..size].starts_with(b"HTTP/1.0 200")
    })
}

fn state(session: &mut Session, include_secret: bool) -> io::Result<Value> {
    let running = match session.child.as_mut() {
        Some(child) => child.try_wait()?.is_none(),
        None => false,
    };
    let mut status = json!({"slot":session.slot,"serial":session.serial,"port":session.port,"user":session.user,"running":running,"ready":running && healthy(session.port)});
    if include_secret {
        status["password"] = json!(session.password);
    }
    Ok(status)
}

pub(crate) fn status() -> io::Result<Value> {
    let mut guard = SESSION.lock().unwrap();
    match guard.as_mut() {
        Some(session) => state(session, false),
        None => Ok(json!({"running":false,"ready":false})),
    }
}

pub(crate) fn start(slot: u8, serial: &str, user: &str, port: u16) -> io::Result<Value> {
    if port < 1024 {
        return Err(error("development port must be at least 1024"));
    }
    let mut guard = SESSION.lock().unwrap();
    if let Some(session) = guard.as_mut() {
        if session.slot != slot
            || session.serial != serial
            || session.port != port
            || session.user != user
        {
            return Err(error("another development session is attached"));
        }
        return state(session, true);
    }
    let device: PathBuf = disk::verified_path(slot, serial)?;
    account(user)?;
    // Avoid reporting an existing listener on the requested development port
    // as the newly launched code-server instance.
    drop(TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))?);
    let secret = password()?;
    mount_disk(&device)?;
    let mut session = Session {
        slot,
        serial: serial.into(),
        port,
        user: user.to_owned(),
        password: secret,
        child: None,
    };
    match launch(user, port, &session.password) {
        Ok(child) => session.child = Some(child),
        Err(err) => {
            if unmount_disk().is_err() {
                *guard = Some(session);
            }
            return Err(err);
        }
    }
    *guard = Some(session);
    state(guard.as_mut().unwrap(), true)
}

pub(crate) fn stop(slot: u8, serial: &str) -> io::Result<Value> {
    let mut guard = SESSION.lock().unwrap();
    let Some(session) = guard.as_mut() else {
        return Ok(json!({"running":false}));
    };
    if session.slot != slot || session.serial != serial {
        return Err(error("development session does not match attachment"));
    }
    if let Some(child) = session.child.as_mut() {
        if child.try_wait()?.is_none() {
            if unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let deadline = Instant::now() + Duration::from_secs(4);
            while child.try_wait()?.is_none() {
                if Instant::now() >= deadline {
                    return Err(error("development server is still stopping"));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        session.child = None;
    }
    unmount_disk()?;
    *guard = None;
    Ok(json!({"running":false}))
}
