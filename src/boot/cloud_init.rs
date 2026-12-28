use crate::api::{Autostart, CloudInit};
use anyhow::{Result, ensure};
use serde_json::json;

const SECTOR: usize = 2048;
const PRIMARY: u32 = 16;
const JOLIET: u32 = 17;
const TERMINATOR: u32 = 18;
const FIRST_FILE: u32 = 25;
pub(crate) const MAX_SEED_IMAGE: usize = 512 << 10;
pub(crate) const AGENT_BOOT: &str = r#"set -eu
device=$(blkid -L CIDATA || blkid -L cidata)
dir=$(mktemp -d /run/remu-agent.XXXXXX)
trap 'umount "$dir" 2>/dev/null || true; rmdir "$dir"' EXIT
mount -t iso9660 -o ro,nosuid,nodev,noexec "$device" "$dir"
if [ -f "$dir/remu-agent-install.sh" ]; then
    sh "$dir/remu-agent-install.sh" "$dir/remu-guest-agent"
else
    sh "$dir/remu_agt.sh" "$dir/remu_agt.bin"
fi"#;
const AUTOSTART_INSTALL: &str = include_str!("../../scripts/remu-autostart-install.sh");

pub(super) fn validate(config: &CloudInit) -> Result<()> {
    let password = &config.password_hash;
    let key = &config.ssh_public_key;
    ensure!(
        !password.is_empty() || !key.is_empty(),
        "cloud-init needs a password hash or an SSH public key"
    );
    ensure!(
        !config.ssh_password_auth || !password.is_empty(),
        "SSH password login requires a cloud-init password hash"
    );
    if !password.is_empty() {
        ensure!(
            valid_password_hash(password),
            "cloud-init requires a SHA-512 crypt password hash"
        );
    }
    if !key.is_empty() {
        let mut fields = key.split_ascii_whitespace();
        let algorithm = fields.next().unwrap_or_default();
        let blob = fields.next().unwrap_or_default();
        ensure!(
            key.len() <= 16 * 1024
                && !key.chars().any(char::is_control)
                && (algorithm.starts_with("ssh-")
                    || algorithm.starts_with("ecdsa-")
                    || algorithm.starts_with("sk-"))
                && !blob.is_empty()
                && blob
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)),
            "cloud-init requires a single OpenSSH public key"
        );
    }
    Ok(())
}

fn valid_password_hash(password: &str) -> bool {
    let Some(fields) = password.strip_prefix("$6$") else {
        return false;
    };
    let mut fields = fields.split('$');
    let mut salt = fields.next().unwrap_or_default();
    if let Some(rounds) = salt.strip_prefix("rounds=") {
        if !rounds
            .parse::<u32>()
            .is_ok_and(|n| (1_000..=1_000_000).contains(&n))
        {
            return false;
        }
        salt = fields.next().unwrap_or_default();
    }
    let hash = fields.next().unwrap_or_default();
    let crypt_char = |b: u8| b.is_ascii_alphanumeric() || b"./".contains(&b);
    (1..=16).contains(&salt.len())
        && salt.bytes().all(crypt_char)
        && hash.len() == 86
        && hash.bytes().all(crypt_char)
        && fields.next().is_none()
}

pub(crate) fn image(
    config: Option<&CloudInit>,
    instance_id: &str,
    mount_path: &str,
    group_users: &[String],
    autostart: Option<&Autostart>,
) -> Result<Vec<u8>> {
    image_with_transfer(
        config,
        instance_id,
        mount_path,
        group_users,
        autostart,
        false,
        false,
    )
}

pub(crate) fn image_with_transfer(
    config: Option<&CloudInit>,
    instance_id: &str,
    mount_path: &str,
    group_users: &[String],
    autostart: Option<&Autostart>,
    transfer: bool,
    install_agent: bool,
) -> Result<Vec<u8>> {
    let mut user = json!({});
    if let Some(config) = config {
        validate(config)?;
        user = json!({ "users": ["default"], "ssh_pwauth": config.ssh_password_auth });
        if !config.password_hash.is_empty() {
            user["password"] = json!(config.password_hash);
            user["chpasswd"] = json!({ "expire": false });
        }
        if !config.ssh_public_key.is_empty() {
            user["ssh_authorized_keys"] = json!([config.ssh_public_key]);
        }
    } else {
        user["users"] = json!([]);
    }
    if !mount_path.is_empty() {
        let mount = "mkdir -p -- \"$1\"; if ! findmnt -n -t virtiofs -S remu-share -M \"$1\" >/dev/null; then mount -t virtiofs remu-share \"$1\"; fi";
        let group = include_str!("cloud-share-group.sh");
        let command = |script: &str| {
            let args = ["sh", "-ec", script, "remu-share", mount_path]
                .into_iter()
                .chain(group_users.iter().map(String::as_str))
                .collect::<Vec<_>>();
            json!([args])
        };
        let mount_and_group = format!("{mount}\n{group}");
        user["bootcmd"] = command(&mount_and_group);
        user["runcmd"] = command(group);
    }
    if autostart.is_some() {
        let mut commands = user["runcmd"].as_array().cloned().unwrap_or_default();
        commands.push(json!(["sh", "-ec", AUTOSTART_INSTALL]));
        user["runcmd"] = json!(commands);
    }
    if transfer {
        let mut commands = user["runcmd"].as_array().cloned().unwrap_or_default();
        commands.push(json!([
            "sh",
            "-ec",
            include_str!("../../scripts/remu-transfer-install.sh")
        ]));
        user["runcmd"] = json!(commands);
    }
    let agent = if install_agent {
        let mut commands = user["bootcmd"].as_array().cloned().unwrap_or_default();
        commands.push(json!(["sh", "-ec", AGENT_BOOT]));
        user["bootcmd"] = json!(commands);
        Some(super::guest_agent::binary()?)
    } else {
        None
    };
    let user = format!("#cloud-config\n{user}\n");
    let meta = format!("{}\n", json!({ "instance-id": instance_id }));
    let startup = autostart.map(Autostart::linux_script);
    let image = iso(
        meta.as_bytes(),
        user.as_bytes(),
        startup.as_deref().map(str::as_bytes),
        agent.as_deref(),
    );
    ensure!(
        image.len() <= MAX_SEED_IMAGE + agent.as_ref().map_or(0, |_| super::guest_agent::MAX_BINARY + 2 * SECTOR),
        "cloud-init seed exceeds size limit"
    );
    Ok(image)
}

fn sector(image: &mut [u8], lba: u32) -> &mut [u8] {
    &mut image[lba as usize * SECTOR..][..SECTOR]
}

fn both16(target: &mut [u8], offset: usize, value: u16) {
    target[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    target[offset + 2..offset + 4].copy_from_slice(&value.to_be_bytes());
}

fn both32(target: &mut [u8], offset: usize, value: u32) {
    target[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    target[offset + 4..offset + 8].copy_from_slice(&value.to_be_bytes());
}

fn directory_record(
    record: &mut [u8],
    lba: u32,
    bytes: u32,
    directory: bool,
    name: &[u8],
) -> usize {
    let size = (33 + name.len()).next_multiple_of(2);
    record[0] = size as u8;
    both32(record, 2, lba);
    both32(record, 10, bytes);
    record[18..25].copy_from_slice(&[124, 1, 1, 0, 0, 0, 0]);
    record[25] = if directory { 2 } else { 0 };
    both16(record, 28, 1);
    record[32] = name.len() as u8;
    record[33..33 + name.len()].copy_from_slice(name);
    size
}

fn ucs2(name: &str) -> Vec<u8> {
    name.encode_utf16().flat_map(u16::to_be_bytes).collect()
}

fn tree(
    image: &mut [u8],
    volume: u32,
    path_le: u32,
    sectors: u32,
    files: [(u32, u32); 2],
    startup: Option<[(u32, u32); 2]>,
    agent: Option<[(u32, u32); 2]>,
) {
    let path_be = path_le + 1;
    let root = path_le + 2;
    // Each path table contains just the root directory with identifier 0.
    let little = sector(image, path_le);
    little[0] = 1;
    little[2..6].copy_from_slice(&root.to_le_bytes());
    little[6..8].copy_from_slice(&1u16.to_le_bytes());
    let big = sector(image, path_be);
    big[0] = 1;
    big[2..6].copy_from_slice(&root.to_be_bytes());
    big[6..8].copy_from_slice(&1u16.to_be_bytes());

    let joliet = volume == JOLIET;
    let descriptor = sector(image, volume);
    descriptor[0] = if joliet { 2 } else { 1 };
    descriptor[1..7].copy_from_slice(b"CD001\x01");
    descriptor[8..72].fill(b' ');
    descriptor[190..813].fill(b' ');
    if joliet {
        for pair in descriptor[8..72].chunks_exact_mut(2) {
            pair.copy_from_slice(&[0, b' ']);
        }
        let label = ucs2("CIDATA");
        descriptor[40..40 + label.len()].copy_from_slice(&label);
        descriptor[88..91].copy_from_slice(b"%/E");
    } else {
        descriptor[40..46].copy_from_slice(b"CIDATA");
    }
    both32(descriptor, 80, sectors);
    both16(descriptor, 120, 1);
    both16(descriptor, 124, 1);
    both16(descriptor, 128, SECTOR as u16);
    both32(descriptor, 132, 10);
    descriptor[140..144].copy_from_slice(&path_le.to_le_bytes());
    descriptor[148..152].copy_from_slice(&path_be.to_be_bytes());
    directory_record(&mut descriptor[156..190], root, SECTOR as u32, true, &[0]);
    for date in descriptor[813..881].chunks_exact_mut(17) {
        date[..16].fill(b'0');
    }
    descriptor[881] = 1;

    let dir = sector(image, root);
    let mut pos = directory_record(dir, root, SECTOR as u32, true, &[0]);
    pos += directory_record(&mut dir[pos..], root, SECTOR as u32, true, &[1]);
    let names = if joliet {
        [ucs2("meta-data;1"), ucs2("user-data;1")]
    } else {
        [b"META_DAT.;1".to_vec(), b"USER_DAT.;1".to_vec()]
    };
    for ((lba, bytes), name) in files.into_iter().zip(names) {
        pos += directory_record(&mut dir[pos..], lba, bytes, false, &name);
    }
    if let Some(files) = startup {
        let names = if joliet {
            [ucs2("remu-startup.sh;1"), ucs2("remu-install.sh;1")]
        } else {
            [b"REMU_CMD.SH;1".to_vec(), b"REMU_INS.SH;1".to_vec()]
        };
        for ((lba, bytes), name) in files.into_iter().zip(names) {
            pos += directory_record(&mut dir[pos..], lba, bytes, false, &name);
        }
    }
    if let Some(files) = agent {
        let names = if joliet {
            [ucs2("remu-guest-agent;1"), ucs2("remu-agent-install.sh;1")]
        } else {
            [b"REMU_AGT.BIN;1".to_vec(), b"REMU_AGT.SH;1".to_vec()]
        };
        for ((lba, bytes), name) in files.into_iter().zip(names) {
            pos += directory_record(&mut dir[pos..], lba, bytes, false, &name);
        }
    }
}

fn iso(meta: &[u8], user: &[u8], startup: Option<&[u8]>, agent: Option<&[u8]>) -> Vec<u8> {
    let meta_start = FIRST_FILE;
    let user_start = meta_start + meta.len().div_ceil(SECTOR) as u32;
    let startup_start = user_start + user.len().div_ceil(SECTOR) as u32;
    let installer_start =
        startup_start + startup.map_or(0, |data| data.len().div_ceil(SECTOR) as u32);
    let agent_start = installer_start
        + if startup.is_some() {
            AUTOSTART_INSTALL.len().div_ceil(SECTOR) as u32
        } else {
            0
        };
    let agent_setup = agent_start + agent.map_or(0, |data| data.len().div_ceil(SECTOR) as u32);
    let installer = super::guest_agent::INSTALL.as_bytes();
    let sectors = agent_setup + agent.map_or(0, |_| installer.len().div_ceil(SECTOR) as u32);
    let mut image = vec![0; sectors as usize * SECTOR];
    let files = [
        (meta_start, meta.len() as u32),
        (user_start, user.len() as u32),
    ];
    let entry = startup.map(|data| {
        [
            (startup_start, data.len() as u32),
            (installer_start, AUTOSTART_INSTALL.len() as u32),
        ]
    });
    let agent_entry = agent.map(|data| [
        (agent_start, data.len() as u32),
        (agent_setup, installer.len() as u32),
    ]);
    tree(&mut image, PRIMARY, 19, sectors, files, entry, agent_entry);
    tree(&mut image, JOLIET, 22, sectors, files, entry, agent_entry);
    sector(&mut image, TERMINATOR)[..7].copy_from_slice(b"\xffCD001\x01");
    image[meta_start as usize * SECTOR..][..meta.len()].copy_from_slice(meta);
    image[user_start as usize * SECTOR..][..user.len()].copy_from_slice(user);
    if let Some(data) = startup {
        image[startup_start as usize * SECTOR..][..data.len()].copy_from_slice(data);
        image[installer_start as usize * SECTOR..][..AUTOSTART_INSTALL.len()]
            .copy_from_slice(AUTOSTART_INSTALL.as_bytes());
    }
    if let Some(data) = agent {
        image[agent_start as usize * SECTOR..][..data.len()].copy_from_slice(data);
        image[agent_setup as usize * SECTOR..][..installer.len()].copy_from_slice(installer);
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Boot;

    fn config() -> CloudInit {
        CloudInit {
            password_hash: format!("$6$rounds=100000$salt${}", "a".repeat(86)),
            ssh_public_key: "ssh-ed25519 AAAA test".into(),
            ssh_password_auth: true,
        }
    }

    #[test]
    fn seed_contains_default_account_settings_and_preserves_instance_identity() -> Result<()> {
        let config = config();
        let id = "vm-11111111111111111111111111111111";
        let data = image(Some(&config), id, "", &[], None)?;
        assert_eq!(data, image(Some(&config), id, "", &[], None)?);
        assert_eq!(&data[PRIMARY as usize * SECTOR + 40..][..6], b"CIDATA");
        let meta = &data[FIRST_FILE as usize * SECTOR..][..SECTOR];
        let meta_end = meta.iter().position(|&b| b == 0).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&meta[..meta_end])?["instance-id"],
            id
        );
        let user = &data[(FIRST_FILE as usize + 1) * SECTOR..];
        let user_end = user.iter().position(|&b| b == 0).unwrap();
        let user = user[..user_end].strip_prefix(b"#cloud-config\n").unwrap();
        let user: serde_json::Value = serde_json::from_slice(user)?;
        assert_eq!(user["users"], json!(["default"]));
        assert_eq!(user["password"], config.password_hash);
        assert_eq!(user["chpasswd"]["expire"], false);
        assert_eq!(user["ssh_authorized_keys"], json!([config.ssh_public_key]));
        assert_eq!(user["ssh_pwauth"], true);
        Ok(())
    }

    #[test]
    fn cloud_init_rejects_plaintext_and_conflicting_seed() {
        let mut config = config();
        config.password_hash = "plain text".into();
        assert!(validate(&config).is_err());
        config.password_hash.clear();
        assert!(validate(&config).is_err());
        config.ssh_password_auth = false;
        assert!(validate(&config).is_ok());
        let mut boot = Boot {
            disk: "/var/lib/remu/volumes/rocky.raw".into(),
            cdrom: "/var/lib/remu/iso/installer.iso".into(),
            cloud_init: Some(config),
            ..Boot::default()
        };
        assert!(crate::boot::validate(&boot).is_ok());
        boot.seed = "/some/seed.iso".into();
        assert!(crate::boot::validate(&boot).is_err());
    }

    #[test]
    fn mount_only_seed_needs_no_login_configuration() -> Result<()> {
        let path = "/mnt/공유 디렉터리";
        let data = image(
            None,
            "vm-test",
            path,
            &["nginx".into(), "missing".into()],
            None,
        )?;
        let user = &data[(FIRST_FILE as usize + 1) * SECTOR..];
        let end = user.iter().position(|&b| b == 0).unwrap();
        let user: serde_json::Value =
            serde_json::from_slice(user[..end].strip_prefix(b"#cloud-config\n").unwrap())?;
        assert_eq!(user["bootcmd"][0][4], path);
        assert_eq!(user["runcmd"][0][4], path);
        for key in ["bootcmd", "runcmd"] {
            assert_eq!(
                &user[key][0].as_array().unwrap()[5..],
                &["nginx", "missing"]
            );
        }
        assert!(
            user["bootcmd"][0][2]
                .as_str()
                .unwrap()
                .contains("usermod -a -G")
        );
        assert_eq!(user["users"], json!([]));
        assert!(user.get("password").is_none());
        Ok(())
    }

    #[test]
    fn autostart_seed_preserves_share_and_login_configuration() -> Result<()> {
        let config = config();
        let startup = Autostart {
            enabled: true,
            restart_on_failure: true,
            command: vec!["/bin/sh".into(), "quoted ' argument".into()],
            ..Default::default()
        };
        let data = image(Some(&config), "vm-test", "/mnt/share", &[], Some(&startup))?;
        let user = &data[(FIRST_FILE as usize + 1) * SECTOR..];
        let end = user.iter().position(|&b| b == 0).unwrap();
        let user: serde_json::Value =
            serde_json::from_slice(user[..end].strip_prefix(b"#cloud-config\n").unwrap())?;
        assert_eq!(user["ssh_authorized_keys"], json!([config.ssh_public_key]));
        assert_eq!(user["bootcmd"][0][4], "/mnt/share");
        assert!(
            user["runcmd"][1][2]
                .as_str()
                .unwrap()
                .contains("remu-autostart.service")
        );
        let script = startup.linux_script();
        assert!(script.starts_with("#!/bin/sh\nrestart=1\nset -- '/bin/sh' 'quoted '\"'\"' argument'\n"));
        assert!(script.contains("run sleep 5"));
        assert!(
            data.windows(script.len())
                .any(|bytes| bytes == script.as_bytes())
        );
        Ok(())
    }

    #[test]
    fn legacy_autostart_runs_once() -> Result<()> {
        let startup: Autostart = serde_json::from_value(json!({
            "enabled": true, "command": ["/bin/sh", "quoted ' argument"]
        }))?;
        assert!(!startup.restart_on_failure);
        let script = startup.linux_script();
        assert!(script.starts_with("#!/bin/sh\nrestart=0\nset -- '/bin/sh' 'quoted '\"'\"' argument'\n"));
        assert!(script.contains("report autostart_poweroff"));
        Ok(())
    }
}
