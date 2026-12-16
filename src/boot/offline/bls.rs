use super::{GrubEntry, filesystem::BootFs, grubenv, validate_boot_path};
use anyhow::{Context, Result, ensure};
use std::cmp::Ordering;

pub(super) fn read(fs: &mut BootFs, boot: &str, config: &str, env: &str) -> Result<GrubEntry> {
    let dir = grubenv(env, "blsdir").unwrap_or("/loader/entries");
    let dir = format!("/{}", dir.trim_start_matches('/'));
    validate_boot_path(&dir)?;
    ensure!(
        !config
            .lines()
            .any(|line| line.trim().starts_with("set blsdir=")),
        "GRUB sets a custom BLS directory in its configuration"
    );
    let dir = format!("{boot}{dir}");
    let id = select(fs.bls_names(&dir)?, config, env)?;
    let path = format!("{dir}/{id}.conf");
    let entry = fs
        .read_config(&path)?
        .with_context(|| format!("missing BLS entry {path}"))?;
    parse(&entry, boot, config, env)
}

fn select(mut ids: Vec<String>, config: &str, env: &str) -> Result<String> {
    ensure!(
        grubenv(env, "prev_saved_entry").is_none(),
        "GRUB has a pending saved entry"
    );
    let mut fallback = false;
    let mut explicit = None;
    let mut bls_loaded = false;
    let mut static_before_bls = false;
    for line in config.lines().map(str::trim) {
        if line == "### BEGIN /etc/grub.d/08_fallback_counting ###" {
            ensure!(
                grubenv(env, "boot_counter").is_none() || grubenv(env, "boot_success") != Some("0"),
                "GRUB fallback boot counting is active"
            );
            fallback = true;
        } else if line == "### END /etc/grub.d/08_fallback_counting ###" {
            fallback = false;
        } else if let Some(value) = line.strip_prefix("set default=") {
            let value = value.trim().trim_matches(['"', '\'']);
            if value == "${next_entry}" || (fallback && value == "1") {
                continue;
            }
            let value = if value == "${saved_entry}" {
                grubenv(env, "saved_entry").unwrap_or("0")
            } else {
                value
            };
            ensure!(
                explicit.is_none_or(|previous| previous == value),
                "ambiguous GRUB BLS default"
            );
            explicit = Some(value);
        } else if line == "blscfg" {
            ensure!(!bls_loaded, "GRUB loads BLS entries more than once");
            bls_loaded = true;
        } else if !bls_loaded && (line.starts_with("menuentry ") || line.starts_with("submenu ")) {
            static_before_bls = true;
        }
    }
    let default = explicit.unwrap_or("0");
    if let Ok(index) = default.parse::<usize>() {
        ensure!(
            !static_before_bls,
            "GRUB adds static menu entries before BLS with a numeric default"
        );
        // GRUB orders BLS entries by descending RPM filename version.
        ids.sort_unstable_by(|a, b| version_order(b, a));
        let selected = ids
            .get(index)
            .context("GRUB BLS default entry is missing")?;
        ensure!(
            ids.iter()
                .filter(|id| version_order(id, selected).is_eq())
                .count()
                == 1,
            "ambiguous GRUB BLS entry order"
        );
        Ok(selected.clone())
    } else {
        ids.into_iter()
            .find(|id| id == default)
            .context("GRUB BLS default entry is missing")
    }
}

fn parse(contents: &str, boot: &str, config: &str, env: &str) -> Result<GrubEntry> {
    let mut entry = GrubEntry::default();
    let mut options = None;
    for line in contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
    {
        let Some((field, value)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let value = value.trim();
        match field {
            "linux" => {
                ensure!(entry.kernel.is_empty(), "BLS entry has multiple kernels");
                validate_boot_path(value)?;
                entry.kernel = format!("{boot}{value}");
            }
            "initrd" => {
                for path in value.split_whitespace() {
                    validate_boot_path(path)?;
                    entry.initrds.push(format!("{boot}{path}"));
                }
            }
            "options" => {
                ensure!(
                    options.replace(value).is_none(),
                    "BLS entry has multiple options lines"
                );
            }
            "devicetree" | "devicetree-overlay" | "efi" => {
                anyhow::bail!("BLS entry uses unsupported {field}");
            }
            _ => {}
        }
    }
    let options = options.context("BLS entry has no kernel arguments")?;
    let first = options.split_whitespace().next().unwrap_or("");
    entry.args = if matches!(first, "$kernelopts" | "${kernelopts}") {
        let kernelopts = grubenv(env, "kernelopts")
            .or_else(|| {
                config.lines().find_map(|line| {
                    line.trim()
                        .strip_prefix("set kernelopts=\"")?
                        .strip_suffix('"')
                })
            })
            .context("GRUB kernelopts was not found")?;
        format!("{kernelopts}{}", &options[first.len()..])
    } else {
        options.to_owned()
    };
    Ok(entry)
}

fn version_order(mut a: &str, mut b: &str) -> Ordering {
    loop {
        let skip = |c: char| !c.is_ascii_alphanumeric() && c != '~' && c != '^';
        a = a.trim_start_matches(skip);
        b = b.trim_start_matches(skip);
        match (a.starts_with('~'), b.starts_with('~')) {
            (true, true) => {
                a = &a[1..];
                b = &b[1..];
                continue;
            }
            (left, right) if left != right => return right.cmp(&left),
            _ => {}
        }
        if a.is_empty() || b.is_empty() {
            return a.is_empty().cmp(&b.is_empty()).reverse();
        }
        match (a.starts_with('^'), b.starts_with('^')) {
            (true, true) => {
                a = &a[1..];
                b = &b[1..];
                continue;
            }
            (left, right) if left != right => return right.cmp(&left),
            _ => {}
        }
        let digits = a.as_bytes()[0].is_ascii_digit();
        if digits != b.as_bytes()[0].is_ascii_digit() {
            return digits.cmp(&b.as_bytes()[0].is_ascii_digit());
        }
        let segment = |c: char| {
            if digits {
                !c.is_ascii_digit()
            } else {
                !c.is_ascii_alphabetic()
            }
        };
        let limit_a = a.find(segment).unwrap_or(a.len());
        let limit_b = b.find(segment).unwrap_or(b.len());
        let (mut left, mut right);
        (left, a) = a.split_at(limit_a);
        (right, b) = b.split_at(limit_b);
        let order = if digits {
            left = left.trim_start_matches('0');
            right = right.trim_start_matches('0');
            left.len().cmp(&right.len()).then_with(|| left.cmp(right))
        } else {
            left.cmp(right)
        };
        if !order.is_eq() {
            return order;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = concat!(
        "set default=\"${next_entry}\"\nset default=\"${saved_entry}\"\n",
        "### BEGIN /etc/grub.d/08_fallback_counting ###\nset default=1\n",
        "### END /etc/grub.d/08_fallback_counting ###\nblscfg\n",
        "menuentry 'UEFI Firmware Settings' {\n}\n",
    );

    #[test]
    fn rocky_bls_prefers_the_latest_kernel_unless_grub_saved_an_entry() -> Result<()> {
        let names = ["host-6.12.0-9", "host-0-rescue", "host-6.12.0-10"]
            .map(str::to_owned)
            .to_vec();
        assert_eq!(select(names.clone(), CONFIG, "")?, "host-6.12.0-10");
        assert!(
            select(
                names.clone(),
                &format!("menuentry 'Other OS' {{\n}}\n{CONFIG}"),
                ""
            )
            .is_err()
        );
        assert_eq!(
            select(names.clone(), CONFIG, "saved_entry=host-6.12.0-9")?,
            "host-6.12.0-9"
        );
        assert!(select(names, CONFIG, "boot_counter=0\nboot_success=0").is_err());
        Ok(())
    }

    #[test]
    fn bls_resolves_files_relative_to_boot_and_keeps_initrd_order() -> Result<()> {
        let entry = parse(
            "linux /vmlinuz\ninitrd /ucode.img\ninitrd /initrd.img\noptions $kernelopts quiet\n",
            "/boot",
            CONFIG,
            "kernelopts=root=UUID=123 ro",
        )?;
        assert_eq!(entry.kernel, "/boot/vmlinuz");
        assert_eq!(entry.initrds, ["/boot/ucode.img", "/boot/initrd.img"]);
        assert_eq!(entry.args, "root=UUID=123 ro quiet");
        Ok(())
    }
}
