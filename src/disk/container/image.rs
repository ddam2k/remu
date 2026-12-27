use super::{DockerArchitecture, MAX_DISK, sparse_copy_range};
use anyhow::{Context, Result, ensure};
use fs_ext4::block_io::BlockDevice;
use gptman::{GPT, GPTHeader};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::FileExt,
};

const SECTOR: u64 = 512;
const EFI: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];
const LINUX: [u8; 16] = [
    0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4,
];

/// Restrict all FAT and ext4 I/O to a single partition of the staging image.
pub(super) struct Partition {
    file: File,
    offset: u64,
    size: u64,
    position: u64,
}

impl Partition {
    fn new(file: &File, gpt: &GPT, index: u32) -> Result<Self> {
        let entry = &gpt[index];
        Ok(Self {
            file: file.try_clone()?,
            offset: entry.starting_lba * SECTOR,
            size: (entry.ending_lba - entry.starting_lba + 1) * SECTOR,
            position: 0,
        })
    }

    fn address(&self, offset: u64, len: usize) -> io::Result<u64> {
        if offset > self.size || len as u64 > self.size - offset {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "outside partition",
            ));
        }
        Ok(self.offset + offset)
    }
}

impl BlockDevice for Partition {
    fn size_bytes(&self) -> u64 {
        self.size
    }

    fn is_writable(&self) -> bool {
        true
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_ext4::Result<()> {
        self.file
            .read_exact_at(buf, self.address(offset, buf.len())?)?;
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_ext4::Result<()> {
        self.file
            .write_all_at(buf, self.address(offset, buf.len())?)?;
        Ok(())
    }

    fn flush(&self) -> fs_ext4::Result<()> {
        // Only an entirely assembled and synced disk is published.
        Ok(())
    }
}

impl Read for Partition {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = buf.len().min((self.size - self.position) as usize);
        let offset = self.address(self.position, count)?;
        self.file.read_exact_at(&mut buf[..count], offset)?;
        self.position += count as u64;
        Ok(count)
    }
}

impl Write for Partition {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let offset = self.address(self.position, buf.len())?;
        self.file.write_all_at(buf, offset)?;
        self.position += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for Partition {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(offset) => self.size.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        };
        self.position = position
            .filter(|&p| p <= self.size)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "outside partition"))?;
        Ok(self.position)
    }
}

fn layout(mut disk: &File) -> Result<GPT> {
    let size = disk.metadata()?.len();
    ensure!(
        (1 << 20..=MAX_DISK).contains(&size) && size % SECTOR == 0,
        "invalid container disk size"
    );
    disk.seek(SeekFrom::Start(SECTOR))?;
    let header = GPTHeader::read_from(&mut disk)?;
    // A supplied base may be untrusted. Bound the partition array before reading it.
    ensure!(
        header.primary_lba == 1
            && header.backup_lba == size / SECTOR - 1
            && header.partition_entry_lba == 2
            && header.size_of_partition_entry == 128
            && (2..=128).contains(&header.number_of_partition_entries)
            && header.last_usable_lba < header.backup_lba,
        "unsupported container GPT"
    );
    header.read_partitions(&mut disk, SECTOR)?;
    let gpt = GPT::read_from(&mut disk, SECTOR)?;
    let esp = &gpt[1];
    let root = &gpt[2];
    ensure!(
        esp.partition_type_guid == EFI
            && root.partition_type_guid == LINUX
            && esp.starting_lba >= header.first_usable_lba
            && esp.starting_lba <= esp.ending_lba
            && esp.ending_lba < root.starting_lba
            && root.starting_lba <= root.ending_lba
            && root.ending_lba <= header.last_usable_lba
            && gpt
                .iter()
                .skip(2)
                .all(|(_, p)| p.partition_type_guid == [0; 16]),
        "container base requires a GPT with an EFI partition followed by the Linux root partition"
    );
    Ok(gpt)
}

pub(super) fn prepare(base: &File, mut output: &File, size: u64) -> Result<Partition> {
    let mut gpt = layout(base)?;
    output.set_len(size)?;
    // Reuse the boot partition without copying any data from the base root.
    sparse_copy_range(base, output, 0..gpt[2].starting_lba * SECTOR)?;
    if size != base.metadata()?.len() {
        gpt.header.update_from(&mut output, SECTOR)?;
        gpt[2].ending_lba = gpt.header.last_usable_lba;
        gpt[2].partition_name = "Container-Root".into();
        GPT::write_protective_mbr_into(&mut output, SECTOR)?;
    }
    gpt.write_into(&mut output)?;
    Partition::new(output, &gpt, 2)
}

pub(super) fn read_uki(disk: &File, arch: DockerArchitecture) -> Result<Vec<u8>> {
    let gpt = layout(disk)?;
    let esp = Partition::new(disk, &gpt, 1)?;
    let fs = fatfs::FileSystem::new(esp, fatfs::FsOptions::new().update_accessed_date(false))?;
    let mut bytes = Vec::new();
    fs.root_dir()
        .open_file(arch.uki())?
        .take((192 << 20) + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 192 << 20, "container UKI exceeds 192 MiB");
    Ok(bytes)
}

pub(super) fn replace_uki(disk: &File, arch: DockerArchitecture, data: &[u8]) -> Result<()> {
    let gpt = layout(disk)?;
    let esp = Partition::new(disk, &gpt, 1)?;
    let fs = fatfs::FileSystem::new(esp, fatfs::FsOptions::new())?;
    {
        let mut file = fs
            .root_dir()
            .open_file(arch.uki())
            .context("open original UKI")?;
        file.truncate()?;
        file.write_all(data)?;
    }
    fs.unmount()?;
    Ok(())
}

#[cfg(test)]
pub(super) fn test_disk() -> Result<File> {
    let mut disk = tempfile::tempfile()?;
    disk.set_len(64 << 20)?;
    let mut gpt = GPT::new_from(&mut disk, SECTOR, [1; 16])?;
    for (index, start, end, kind) in [
        (1, 2048, 4095, EFI),
        (2, 4096, gpt.header.last_usable_lba, LINUX),
    ] {
        gpt[index] = gptman::GPTPartitionEntry {
            partition_type_guid: kind,
            unique_partition_guid: [index as u8 + 1; 16],
            starting_lba: start,
            ending_lba: end,
            attribute_bits: 0,
            partition_name: "test".into(),
        };
    }
    GPT::write_protective_mbr_into(&mut disk, SECTOR)?;
    gpt.write_into(&mut disk)?;
    Ok(disk)
}

#[cfg(test)]
pub(super) fn test_root(file: &File) -> Result<Partition> {
    Partition::new(file, &layout(file)?, 2)
}

#[cfg(test)]
#[test]
fn grow_keeps_the_esp_and_rebuilds_both_gpt_headers() -> Result<()> {
    let source = test_disk()?;
    let mut output = tempfile::tempfile()?;
    source.write_all_at(b"boot", 2048 * SECTOR)?;
    source.write_all_at(b"old", 4096 * SECTOR)?;
    let root = prepare(&source, &output, 128 << 20)?;
    let mut boot = [0; 4];
    output.read_exact_at(&mut boot, 2048 * SECTOR)?;
    assert_eq!(&boot, b"boot");
    let mut old = [0xff; 3];
    BlockDevice::read_at(&root, 0, &mut old)?;
    assert_eq!(old, [0; 3]);
    let primary = layout(&output)?;
    assert_eq!(primary[2].ending_lba, primary.header.last_usable_lba);
    output.seek(SeekFrom::End(-512))?;
    let backup = GPTHeader::read_from(&mut output)?;
    assert_eq!(backup.read_partitions(&mut output, SECTOR)?[1], primary[2]);
    Ok(())
}
