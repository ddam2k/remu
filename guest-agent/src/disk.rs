use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Serialize)]
pub struct Device {
    slot: u8,
    pci_address: String,
    serial: String,
    name: String,
    device_number: String,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn busy(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::ResourceBusy, message.into())
}

fn address(slot: u8) -> io::Result<String> {
    if !(13..=19).contains(&slot) {
        return Err(invalid("slot must be a REMu data disk slot (13..19)"));
    }
    Ok(format!("0000:00:{slot:02x}.0"))
}

fn validate_serial(serial: &str) -> io::Result<()> {
    if !serial.starts_with("remu-")
        || serial == "remu-virtio-disk"
        || serial.len() > 20
        || !serial
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    {
        return Err(invalid("invalid virtual disk serial"));
    }
    Ok(())
}

fn read_value(path: &Path) -> io::Result<String> {
    Ok(fs::read_to_string(path)?.trim().to_owned())
}

fn pci_path(slot: u8) -> io::Result<PathBuf> {
    Ok(Path::new("/sys/bus/pci/devices").join(address(slot)?))
}

fn inspect_at(slot: u8, sys: &Path) -> io::Result<Option<Device>> {
    let pci_address = address(slot)?;
    let pci = sys.join("bus/pci/devices").join(&pci_address);
    let path = match fs::canonicalize(&pci) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if read_value(&path.join("vendor"))? != "0x1af4"
        || read_value(&path.join("device"))? != "0x1001"
    {
        return Err(invalid("slot does not contain a REMu VirtIO block device"));
    }
    let mut found = None;
    for block in fs::read_dir(sys.join("block"))? {
        let block = block?;
        let canonical = fs::canonicalize(block.path())?;
        if !canonical.starts_with(&path) {
            continue;
        }
        if found.is_some() {
            return Err(invalid("multiple block devices found in a data disk slot"));
        }
        let name = block
            .file_name()
            .into_string()
            .map_err(|_| invalid("invalid block device name"))?;
        if name.len() <= 2
            || !name.starts_with("vd")
            || !name[2..].bytes().all(|byte| byte.is_ascii_lowercase())
        {
            return Err(invalid("unexpected VirtIO block device name"));
        }
        let serial = read_value(&block.path().join("serial"))?;
        validate_serial(&serial)?;
        found = Some(Device {
            slot,
            pci_address: pci_address.clone(),
            serial,
            name,
            device_number: read_value(&block.path().join("dev"))?,
        });
    }
    Ok(found)
}

pub fn inspect(slot: u8) -> io::Result<Option<Device>> {
    inspect_at(slot, Path::new("/sys"))
}

pub(crate) fn verified_path(slot: u8, serial: &str) -> io::Result<PathBuf> {
    let device = inspect(slot)?.ok_or_else(|| invalid("requested disk is not present"))?;
    verify_serial(&device, serial)?;
    let path = Path::new("/dev").join(&device.name);
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.file_type().is_block_device()
        || device_number(metadata.rdev()) != device.device_number
    {
        return Err(invalid("unexpected guest block device"));
    }
    Ok(path)
}

fn verify_serial(device: &Device, expected: &str) -> io::Result<()> {
    validate_serial(expected)?;
    if device.serial != expected {
        return Err(invalid(
            "block device serial does not match the requested attachment",
        ));
    }
    Ok(())
}

pub fn rescan(slot: u8, serial: &str) -> io::Result<Device> {
    address(slot)?;
    validate_serial(serial)?;
    if let Some(device) = inspect(slot)? {
        verify_serial(&device, serial)?;
        return Ok(device);
    }
    fs::write("/sys/bus/pci/rescan", b"1\n")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(device) = inspect(slot)? {
            verify_serial(&device, serial)?;
            return Ok(device);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "guest did not discover the requested disk",
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn related_devices(device: &Device) -> io::Result<Vec<String>> {
    let block = Path::new("/sys/block").join(&device.name);
    if !fs::read_dir(block.join("holders"))?
        .collect::<io::Result<Vec<_>>>()?
        .is_empty()
    {
        return Err(busy("disk has active block-device holders"));
    }
    let mut numbers = vec![device.device_number.clone()];
    for item in fs::read_dir(&block)? {
        let item = item?;
        if item.path().join("partition").is_file() {
            if !fs::read_dir(item.path().join("holders"))?
                .collect::<io::Result<Vec<_>>>()?
                .is_empty()
            {
                return Err(busy("disk partition has active block-device holders"));
            }
            numbers.push(read_value(&item.path().join("dev"))?);
        }
    }
    Ok(numbers)
}

fn mountinfo_contains(mountinfo: &str, numbers: &[String]) -> bool {
    mountinfo.lines().any(|line| {
        line.split_whitespace()
            .nth(2)
            .is_some_and(|number| numbers.iter().any(|expected| expected == number))
    })
}

fn check_mounts(numbers: &[String]) -> io::Result<()> {
    // Check all visible mount namespaces, including containers in the guest.
    for process in fs::read_dir("/proc")? {
        let process = process?;
        if !process
            .file_name()
            .to_string_lossy()
            .bytes()
            .all(|byte| byte.is_ascii_digit())
        {
            continue;
        }
        match fs::read_to_string(process.path().join("mountinfo")) {
            Ok(mountinfo) if mountinfo_contains(&mountinfo, numbers) => {
                return Err(busy("disk or partition is mounted"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn device_number(dev: u64) -> String {
    format!("{}:{}", libc::major(dev), libc::minor(dev))
}

fn check_swap(numbers: &[String]) -> io::Result<()> {
    for line in fs::read_to_string("/proc/swaps")?.lines().skip(1) {
        let path = line
            .split_whitespace()
            .next()
            .ok_or_else(|| invalid("invalid swap entry"))?;
        let metadata = fs::metadata(path)?;
        let number = if metadata.file_type().is_block_device() {
            device_number(metadata.rdev())
        } else {
            device_number(metadata.dev())
        };
        if numbers.contains(&number) {
            return Err(busy("disk or partition is in use as swap"));
        }
    }
    Ok(())
}

fn exclusive_disk(device: &Device) -> io::Result<File> {
    let path = Path::new("/dev").join(&device.name);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EXCL | libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_block_device()
        || device_number(metadata.rdev()) != device.device_number
    {
        return Err(invalid("block device changed while preparing removal"));
    }
    Ok(file)
}

pub fn remove(slot: u8, serial: &str) -> io::Result<()> {
    address(slot)?;
    validate_serial(serial)?;
    let device = inspect(slot)?.ok_or_else(|| invalid("requested disk is not present"))?;
    verify_serial(&device, serial)?;
    let numbers = related_devices(&device)?;
    check_mounts(&numbers)?;
    check_swap(&numbers)?;
    // Retain the kernel's exclusive block-device claim through the removal.
    let file = exclusive_disk(&device)?;
    check_mounts(&numbers)?;
    check_swap(&numbers)?;
    file.sync_all()?;
    let current = inspect(slot)?.ok_or_else(|| invalid("requested disk disappeared"))?;
    verify_serial(&current, serial)?;
    if current.device_number != device.device_number {
        return Err(invalid("block device changed before removal"));
    }
    fs::write(pci_path(slot)?.join("remove"), b"1\n")?;
    drop(file);
    if inspect(slot)?.is_some() {
        return Err(busy("guest did not remove the disk"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_data_slot_and_serial() {
        assert_eq!(address(13).unwrap(), "0000:00:0d.0");
        assert_eq!(address(19).unwrap(), "0000:00:13.0");
        assert!(address(4).is_err());
        assert!(address(20).is_err());
        assert!(validate_serial("remu-123_abc").is_ok());
        assert!(validate_serial("../dev/sda").is_err());
        assert!(validate_serial("").is_err());
        assert!(validate_serial("remu-virtio-disk").is_err());
        assert!(validate_serial(&"x".repeat(21)).is_err());
    }

    #[test]
    fn detects_mounts_on_partitions_by_device_number() {
        let numbers = vec!["254:16".into(), "254:17".into()];
        assert!(mountinfo_contains(
            "43 31 254:17 / /mnt/data rw - ext4 /dev/vdb1 rw",
            &numbers
        ));
        assert!(!mountinfo_contains(
            "44 31 254:1 / / rw - ext4 /dev/vda1 rw",
            &numbers
        ));
    }

    #[test]
    fn rejects_serial_mismatch() {
        let device = Device {
            slot: 13,
            pci_address: "0000:00:0d.0".into(),
            serial: "remu-123".into(),
            name: "vdb".into(),
            device_number: "254:16".into(),
        };
        assert!(verify_serial(&device, "remu-123").is_ok());
        assert!(verify_serial(&device, "remu-456").is_err());
    }
}
