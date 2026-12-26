//! ARM64 Linux boot protocol and the remu virtual board's device tree.
pub(crate) mod rtc;

use crate::{api::Boot, memory::Memory};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader, Read},
};

pub(crate) const RAM_BASE: u64 = 0x4000_0000;
pub(crate) const GIC_DIST: u64 = 0x0800_0000;
pub(crate) const GIC_CPU: u64 = 0x0801_0000;
pub(crate) const UART_BASE: u64 = 0x0900_0000;
pub(crate) const UART_SPI: u32 = 1;
pub(crate) const VIRTIO_BASE: u64 = 0x0a00_0000;
pub(crate) const VIRTIO_STRIDE: u64 = 0x200;
pub(crate) const VIRTIO_SPI: u32 = 16;
pub(crate) const FLASH_SIZE: u64 = 64 << 20;
pub(crate) const FW_CFG_BASE: u64 = 0x0902_0000;
pub(crate) const RTC_BASE: u64 = 0x0901_0000;
pub(crate) const RTC_SPI: u32 = 2;
pub(crate) const VSOCK_BASE: u64 = 0x0a01_0000;
pub(crate) const VSOCK_SPI: u32 = 31;

#[derive(Default)]
struct Fdt {
    structure: Vec<u8>,
    strings: Vec<u8>,
    names: HashMap<String, u32>,
}

impl Fdt {
    fn word(&mut self, value: u32) {
        self.structure.extend(value.to_be_bytes());
    }
    fn pad(&mut self) {
        self.structure
            .resize(self.structure.len().next_multiple_of(4), 0);
    }
    fn begin(&mut self, name: &str) {
        self.word(1);
        self.structure.extend(name.as_bytes());
        self.structure.push(0);
        self.pad();
    }
    fn end(&mut self) {
        self.word(2);
    }
    fn property(&mut self, name: &str, value: &[u8]) {
        let offset = *self.names.entry(name.to_owned()).or_insert_with(|| {
            let offset = self.strings.len() as u32;
            self.strings.extend(name.as_bytes());
            self.strings.push(0);
            offset
        });
        self.word(3);
        self.word(value.len() as u32);
        self.word(offset);
        self.structure.extend(value);
        self.pad();
    }
    fn cells(&mut self, name: &str, cells: &[u32]) {
        let bytes: Vec<_> = cells.iter().flat_map(|cell| cell.to_be_bytes()).collect();
        self.property(name, &bytes);
    }
    fn string(&mut self, name: &str, value: &str) {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        self.property(name, &bytes);
    }
    fn reg(&mut self, ranges: &[(u64, u64)]) {
        let bytes: Vec<_> = ranges
            .iter()
            .flat_map(|(address, size)| address.to_be_bytes().into_iter().chain(size.to_be_bytes()))
            .collect();
        self.property("reg", &bytes);
    }
    fn finish(mut self) -> Vec<u8> {
        self.word(9);
        let strings_offset = 56 + self.structure.len() as u32;
        let header = [
            0xd00d_feed,
            strings_offset + self.strings.len() as u32,
            56,
            strings_offset,
            40,
            17,
            16,
            0,
            self.strings.len() as u32,
            self.structure.len() as u32,
        ];
        let mut data: Vec<_> = header.into_iter().flat_map(u32::to_be_bytes).collect();
        data.extend([0; 16]); // terminated memory reservation map
        data.extend(self.structure);
        data.extend(self.strings);
        data
    }
}

fn tree(
    memory_size: u64,
    cpus: u8,
    args: &str,
    initrd: Option<(u64, u64)>,
    block: bool,
    nics: usize,
    uefi: bool,
    agent: bool,
    cuda: bool,
) -> Vec<u8> {
    let mut fdt = Fdt::default();
    fdt.begin("");
    fdt.string("compatible", "remu,arm64-virt");
    fdt.cells("#address-cells", &[2]);
    fdt.cells("#size-cells", &[2]);
    fdt.cells("interrupt-parent", &[1]);
    fdt.begin("chosen");
    fdt.string("bootargs", args);
    fdt.string("stdout-path", "/uart@9000000:115200n8");
    if let Some((start, end)) = initrd {
        fdt.property("linux,initrd-start", &start.to_be_bytes());
        fdt.property("linux,initrd-end", &end.to_be_bytes());
    }
    fdt.end();
    fdt.begin("memory@40000000");
    fdt.string("device_type", "memory");
    fdt.reg(&[(RAM_BASE, memory_size)]);
    fdt.end();
    fdt.begin("cpus");
    fdt.cells("#address-cells", &[1]);
    fdt.cells("#size-cells", &[0]);
    for cpu in 0..cpus {
        fdt.begin(&format!("cpu@{cpu:x}"));
        fdt.string("device_type", "cpu");
        fdt.string("compatible", "arm,armv8");
        fdt.cells("reg", &[u32::from(cpu)]);
        fdt.string("enable-method", "psci");
        fdt.end();
    }
    fdt.end();
    fdt.begin("psci");
    fdt.string("compatible", "arm,psci-0.2");
    fdt.string("method", "hvc");
    fdt.end();
    fdt.begin("intc@8000000");
    fdt.string("compatible", "arm,cortex-a15-gic");
    fdt.property("interrupt-controller", &[]);
    fdt.cells("#interrupt-cells", &[3]);
    fdt.cells("#address-cells", &[0]);
    fdt.cells("phandle", &[1]);
    fdt.reg(&[(GIC_DIST, 0x1000), (GIC_CPU, 0x2000)]);
    fdt.end();
    fdt.begin("timer");
    fdt.string("compatible", "arm,armv8-timer");
    let ppi_flags = ((1u32 << cpus) - 1) << 8 | 8;
    fdt.cells(
        "interrupts",
        &[
            1, 13, ppi_flags, 1, 14, ppi_flags, 1, 11, ppi_flags, 1, 10, ppi_flags,
        ],
    );
    fdt.end();
    fdt.begin("uart@9000000");
    if uefi {
        fdt.property("compatible", b"arm,pl011\0arm,primecell\0");
        fdt.cells("clocks", &[2, 2]);
        fdt.property("clock-names", b"uartclk\0apb_pclk\0");
    } else {
        fdt.string("compatible", "ns16550a");
        fdt.cells("clock-frequency", &[1_843_200]);
        fdt.cells("reg-shift", &[2]);
        fdt.cells("reg-io-width", &[4]);
    }
    fdt.reg(&[(UART_BASE, 0x1000)]);
    fdt.cells("interrupts", &[0, UART_SPI, 4]);
    fdt.end();
    fdt.begin("apb-clock");
    fdt.string("compatible", "fixed-clock");
    fdt.cells("#clock-cells", &[0]);
    fdt.cells("clock-frequency", &[24_000_000]);
    fdt.cells("phandle", &[2]);
    fdt.end();
    fdt.begin("rtc@9010000");
    fdt.property("compatible", b"arm,pl031\0arm,primecell\0");
    fdt.reg(&[(RTC_BASE, 0x1000)]);
    fdt.cells("interrupts", &[0, RTC_SPI, 4]);
    fdt.cells("clocks", &[2]);
    fdt.string("clock-names", "apb_pclk");
    fdt.end();
    if uefi {
        fdt.begin("flash@0");
        fdt.string("compatible", "cfi-flash");
        fdt.reg(&[(0, FLASH_SIZE), (FLASH_SIZE, FLASH_SIZE)]);
        fdt.cells("bank-width", &[4]);
        fdt.end();
        fdt.begin("fw-cfg@9020000");
        fdt.string("compatible", "qemu,fw-cfg-mmio");
        fdt.reg(&[(FW_CFG_BASE, 0x18)]);
        fdt.property("dma-coherent", &[]);
        fdt.end();
    }
    for index in 0..=nics + usize::from(cuda) {
        if index == 0 && !block {
            continue;
        }
        let address = VIRTIO_BASE + index as u64 * VIRTIO_STRIDE;
        fdt.begin(&format!("virtio_mmio@{address:x}"));
        fdt.string("compatible", "virtio,mmio");
        fdt.reg(&[(address, VIRTIO_STRIDE)]);
        fdt.cells("interrupts", &[0, VIRTIO_SPI + index as u32, 4]);
        fdt.end();
    }
    if agent {
        fdt.begin(&format!("virtio_mmio@{VSOCK_BASE:x}"));
        fdt.string("compatible", "virtio,mmio");
        fdt.reg(&[(VSOCK_BASE, VIRTIO_STRIDE)]);
        fdt.cells("interrupts", &[0, VSOCK_SPI, 4]);
        fdt.end();
    }
    fdt.end();
    fdt.finish()
}

fn image(path: &str, limit: usize, compressed: bool) -> Result<Vec<u8>> {
    let mut file = BufReader::new(File::open(path).with_context(|| format!("open {path}"))?);
    let gzip = compressed && file.fill_buf()?.starts_with(&[0x1f, 0x8b]);
    let reader: Box<dyn Read> = if gzip {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut data = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut data)?;
    ensure!(
        !data.is_empty() && data.len() <= limit,
        "boot image exceeds guest RAM"
    );
    Ok(data)
}

fn kernel_image(path: &str, limit: usize) -> Result<Vec<u8>> {
    let data = image(path, limit, true)?;
    // Linux EFI zboot wraps the ordinary ARM64 Image in a PE executable.
    // The header records the compressed payload offset, length and format.
    if data.len() >= 64 && data.starts_with(b"MZ") && &data[4..8] == b"zimg" {
        let start = crate::boot::le32(&data, 8) as usize;
        let size = crate::boot::le32(&data, 12) as usize;
        let end = start
            .checked_add(size)
            .context("EFI zboot payload overflow")?;
        ensure!(
            start >= 64 && end <= data.len(),
            "invalid EFI zboot payload range"
        );
        ensure!(
            &data[24..29] == b"gzip\0",
            "unsupported EFI zboot compression"
        );
        let mut kernel = Vec::new();
        flate2::read::GzDecoder::new(&data[start..end])
            .take(limit as u64 + 1)
            .read_to_end(&mut kernel)?;
        ensure!(
            kernel.len() <= limit,
            "decompressed EFI zboot image exceeds guest RAM"
        );
        return Ok(kernel);
    }
    Ok(data)
}

pub(crate) fn load(memory: &mut Memory, boot: &Boot, nics: usize) -> Result<(u64, u64)> {
    if boot.kernel.is_empty() && boot.firmware == "uefi" {
        let dt = tree(
            memory.len as u64,
            boot.cpus,
            "",
            None,
            true,
            nics,
            true,
            boot.guest_agent,
            boot.dxg_proxy,
        );
        ensure!(
            memory.write(RAM_BASE, &dt),
            "UEFI device tree does not fit guest RAM"
        );
        return Ok((0, RAM_BASE));
    }
    let kernel = kernel_image(&boot.kernel, memory.len)?;
    ensure!(
        kernel.len() >= 64 && &kernel[56..60] == b"ARM\x64",
        "kernel must be an ARM64 Linux Image (optionally gzip-compressed)"
    );
    let image_size = crate::boot::le64(&kernel, 16);
    let text_offset = if image_size == 0 {
        0x80000
    } else {
        crate::boot::le64(&kernel, 8)
    };
    let entry = RAM_BASE
        .checked_add(text_offset)
        .context("ARM64 kernel address overflow")?;
    let kernel_end = entry
        .checked_add(image_size.max(kernel.len() as u64))
        .context("ARM64 kernel size overflow")?;
    let dtb = (RAM_BASE + memory.len as u64 - (2 << 20)) & !((2 << 20) - 1);
    ensure!(
        kernel_end <= dtb && memory.write(entry, &kernel),
        "ARM64 kernel overlaps boot data"
    );
    let initrd = if boot.initrd.is_empty() {
        None
    } else {
        let data = image(&boot.initrd, (dtb - kernel_end) as usize, false)?;
        let address = (dtb - data.len() as u64) & !0xfff;
        ensure!(
            address >= kernel_end && memory.write(address, &data),
            "initrd overlaps kernel"
        );
        Some((address, address + data.len() as u64))
    };
    let dt = tree(
        memory.len as u64,
        boot.cpus,
        &format!("console=ttyS0,115200 {}", boot.append),
        initrd,
        !boot.disk.is_empty(),
        nics,
        false,
        boot.guest_agent,
        boot.dxg_proxy,
    );
    ensure!(memory.write(dtb, &dt), "device tree does not fit guest RAM");
    Ok((entry, dtb))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn arm64_memory_and_device_tree_use_the_same_physical_layout() -> Result<()> {
        let mut ram = Memory::contiguous_shared(256 << 20, RAM_BASE)?;
        assert!(ram.shared_fd().is_some());
        assert_eq!(ram.slots(), vec![(RAM_BASE, 0, 256 << 20, false)]);
        assert!(ram.offset(0, 1).is_none());
        assert!(ram.offset(UART_BASE, 4).is_none());
        let dt = tree(
            ram.len as u64,
            4,
            "console=ttyS0",
            None,
            true,
            1,
            false,
            true,
            true,
        );
        assert_eq!(
            u32::from_be_bytes(dt[0..4].try_into().unwrap()),
            0xd00d_feed
        );
        assert_eq!(
            u32::from_be_bytes(dt[4..8].try_into().unwrap()) as usize,
            dt.len()
        );
        for node in [
            "cpu@0",
            "cpu@1",
            "cpu@2",
            "cpu@3",
            "memory@40000000",
            "uart@9000000",
            "apb-clock",
            "rtc@9010000",
            "arm,pl031",
            "virtio_mmio@a000000",
            "virtio_mmio@a000200",
            "virtio_mmio@a000400",
            "virtio_mmio@a010000",
        ] {
            assert!(dt.windows(node.len()).any(|bytes| bytes == node.as_bytes()));
        }
        assert!(ram.write(RAM_BASE + 0x1000, &dt));
        let mut copy = vec![0; dt.len()];
        assert!(ram.read(RAM_BASE + 0x1000, &mut copy));
        assert_eq!(dt, copy);
        Ok(())
    }

    #[test]
    fn arm64_uefi_places_the_fdt_at_ram_base() -> Result<()> {
        let mut ram = Memory::contiguous(256 << 20, RAM_BASE)?;
        let boot = Boot {
            firmware: "uefi".into(),
            disk: "boot.raw".into(),
            cpus: 2,
            ..Boot::default()
        };
        assert_eq!(load(&mut ram, &boot, 0)?, (0, RAM_BASE));
        let mut header = [0u8; 8];
        assert!(ram.read(RAM_BASE, &mut header));
        assert_eq!(&header[..4], &0xd00d_feedu32.to_be_bytes());
        let mut dt = vec![0; u32::from_be_bytes(header[4..8].try_into().unwrap()) as usize];
        assert!(ram.read(RAM_BASE, &mut dt));
        for node in [
            "flash@0",
            "arm,pl011",
            "rtc@9010000",
            "fw-cfg@9020000",
            "cpu@1",
        ] {
            assert!(dt.windows(node.len()).any(|bytes| bytes == node.as_bytes()));
        }
        Ok(())
    }

    #[test]
    fn arm64_linux_boot_loads_efi_zboot_payload() -> Result<()> {
        let mut kernel = vec![0u8; 4096];
        kernel[8..16].copy_from_slice(&0x80000u64.to_le_bytes());
        kernel[16..24].copy_from_slice(&4096u64.to_le_bytes());
        kernel[56..60].copy_from_slice(b"ARM\x64");
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&kernel)?;
        let payload = encoder.finish()?;
        let mut wrapper = vec![0u8; 64];
        wrapper[..2].copy_from_slice(b"MZ");
        wrapper[4..8].copy_from_slice(b"zimg");
        wrapper[8..12].copy_from_slice(&64u32.to_le_bytes());
        wrapper[12..16].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        wrapper[24..29].copy_from_slice(b"gzip\0");
        wrapper.extend(payload);
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(&wrapper)?;
        let mut memory = Memory::contiguous(256 << 20, RAM_BASE)?;
        let (entry, dtb) = load(
            &mut memory,
            &Boot {
                kernel: file.path().to_string_lossy().into_owned(),
                ..Boot::default()
            },
            0,
        )?;
        assert_eq!(entry, RAM_BASE + 0x80000);
        let mut copy = vec![0; kernel.len()];
        assert!(memory.read(entry, &mut copy));
        assert_eq!(copy, kernel);
        assert_eq!(dtb % (2 << 20), 0);
        Ok(())
    }
}
