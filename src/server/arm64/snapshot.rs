use super::Transport;
use crate::{api::RestoreClock, machine::uart::Uart};
use anyhow::{Context, Result, ensure};
use kvm_bindings::*;
use kvm_ioctls::{DeviceFd, VcpuFd};
use serde::{Deserialize, Serialize};
use std::{
    mem::offset_of,
    time::{SystemTime, UNIX_EPOCH},
};

const TIMER_CNT: u64 = KVM_REG_ARM64
    | KVM_REG_SIZE_U64
    | KVM_REG_ARM64_SYSREG as u64
    | (3 << 14)
    | (3 << 11)
    | (14 << 7)
    | (3 << 3)
    | 2;

#[derive(Serialize, Deserialize)]
pub(super) struct CpuState {
    regs: Vec<(u64, Vec<u8>)>,
    mp: u32,
}

fn core_id(offset: usize, size: u64) -> u64 {
    KVM_REG_ARM64 | size | u64::from(KVM_REG_ARM_CORE) | (offset / 4) as u64
}

// The Tegra 4.9 kernel lists every 32-bit word of kvm_regs as a 64-bit
// register, including invalid offsets and the 128-bit SIMD registers.
fn register_ids(cpu: &VcpuFd) -> Result<Vec<u64>> {
    let mut list = RegList::new(500)?;
    cpu.get_reg_list(&mut list)?;
    let mut ids = list
        .as_slice()
        .iter()
        .copied()
        .filter(|id| id & u64::from(KVM_REG_ARM_COPROC_MASK) != u64::from(KVM_REG_ARM_CORE))
        .collect::<Vec<_>>();
    let base = offset_of!(kvm_regs, regs);
    for i in 0..31 {
        ids.push(core_id(
            base + offset_of!(user_pt_regs, regs) + i * 8,
            KVM_REG_SIZE_U64,
        ));
    }
    for offset in [
        base + offset_of!(user_pt_regs, sp),
        base + offset_of!(user_pt_regs, pc),
        base + offset_of!(user_pt_regs, pstate),
        offset_of!(kvm_regs, sp_el1),
        offset_of!(kvm_regs, elr_el1),
    ] {
        ids.push(core_id(offset, KVM_REG_SIZE_U64));
    }
    for i in 0..KVM_NR_SPSR as usize {
        ids.push(core_id(
            offset_of!(kvm_regs, spsr) + i * 8,
            KVM_REG_SIZE_U64,
        ));
    }
    let fp = offset_of!(kvm_regs, fp_regs);
    for i in 0..32 {
        ids.push(core_id(
            fp + offset_of!(user_fpsimd_state, vregs) + i * 16,
            KVM_REG_SIZE_U128,
        ));
    }
    for offset in [
        offset_of!(user_fpsimd_state, fpsr),
        offset_of!(user_fpsimd_state, fpcr),
    ] {
        ids.push(core_id(fp + offset, KVM_REG_SIZE_U32));
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

fn register_size(id: u64) -> Result<usize> {
    let size = 1usize
        .checked_shl(((id & KVM_REG_SIZE_MASK) >> KVM_REG_SIZE_SHIFT) as u32)
        .context("invalid ARM register size")?;
    ensure!(size <= 256, "unsupported ARM register size");
    Ok(size)
}

pub(super) fn capture_cpu(cpu: &VcpuFd) -> Result<CpuState> {
    let mut regs = Vec::new();
    for id in register_ids(cpu)? {
        let mut value = vec![0; register_size(id)?];
        cpu.get_one_reg(id, &mut value)
            .with_context(|| format!("read ARM register {id:#x}"))?;
        regs.push((id, value));
    }
    Ok(CpuState {
        regs,
        mp: cpu.get_mp_state()?.mp_state,
    })
}

pub(super) fn restore_cpu(cpu: &VcpuFd, state: &CpuState) -> Result<()> {
    let ids = register_ids(cpu)?;
    ensure!(
        ids.iter().copied().eq(state.regs.iter().map(|(id, _)| *id)),
        "ARM KVM register set differs from snapshot"
    );
    for (id, value) in &state.regs {
        ensure!(
            value.len() == register_size(*id)?,
            "invalid ARM snapshot register size"
        );
        if *id == TIMER_CNT {
            continue;
        }
        if let Err(error) = cpu.set_one_reg(*id, value) {
            let mut current = vec![0; value.len()];
            // Read-only identification registers must match on the destination.
            cpu.get_one_reg(*id, &mut current)?;
            if current != *value {
                return Err(error).with_context(|| format!("restore ARM register {id:#x}"));
            }
        }
    }
    cpu.set_mp_state(kvm_mp_state { mp_state: state.mp })?;
    Ok(())
}

pub(super) fn wall_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

pub(super) fn restore_timer(
    cpu: &VcpuFd,
    state: &CpuState,
    clock: RestoreClock,
    captured_at: u64,
) -> Result<()> {
    let (_, bytes) = state
        .regs
        .iter()
        .find(|(id, _)| *id == TIMER_CNT)
        .context("missing ARM virtual counter")?;
    let mut count = u64::from_ne_bytes(bytes.as_slice().try_into()?);
    if clock == RestoreClock::Realtime {
        let frequency: u64;
        unsafe {
            std::arch::asm!("mrs {}, cntfrq_el0", out(reg) frequency);
        }
        count = count.wrapping_add(
            ((u128::from(wall_ns().saturating_sub(captured_at)) * u128::from(frequency))
                / 1_000_000_000) as u64,
        );
    }
    cpu.set_one_reg(TIMER_CNT, &count.to_ne_bytes())?;
    Ok(())
}

const DIST: u32 = KVM_DEV_ARM_VGIC_GRP_DIST_REGS;
const CPU: u32 = KVM_DEV_ARM_VGIC_GRP_CPU_REGS;

fn gic_registers(cpus: u8) -> Vec<(u32, u64)> {
    let mut regs = vec![(DIST, 0)];
    for cpu in 0..cpus {
        let base = u64::from(cpu) << 32;
        for offset in [0x100, 0x200, 0x300, 0xc00, 0xc04] {
            regs.push((DIST, base | offset));
        }
        for offset in (0x400..0x420).step_by(4).chain((0xf20..0xf30).step_by(4)) {
            regs.push((DIST, base | offset));
        }
        for offset in [0, 4, 8, 0x1c] {
            regs.push((CPU, base | offset));
        }
    }
    for offset in [0x104, 0x204, 0x304, 0xc08, 0xc0c] {
        regs.push((DIST, offset));
    }
    for offset in (0x420..0x440).step_by(4).chain((0x820..0x840).step_by(4)) {
        regs.push((DIST, offset));
    }
    regs
}

fn get_attr(gic: &DeviceFd, group: u32, attr: u64) -> Result<u32> {
    let mut value = 0u32;
    let mut request = kvm_device_attr {
        flags: 0,
        group,
        attr,
        addr: &mut value as *mut u32 as u64,
    };
    unsafe { gic.get_device_attr(&mut request) }
        .with_context(|| format!("read VGIC register {group}:{attr:#x}"))?;
    Ok(value)
}

fn set_attr(gic: &DeviceFd, group: u32, attr: u64, value: u32) -> Result<()> {
    gic.set_device_attr(&kvm_device_attr {
        flags: 0,
        group,
        attr,
        addr: &value as *const u32 as u64,
    })
    .with_context(|| format!("restore VGIC register {group}:{attr:#x}"))
}

pub(super) fn capture_gic(gic: &DeviceFd, cpus: u8) -> Result<Vec<(u32, u64, u32)>> {
    let mut regs = Vec::new();
    for (group, attr) in gic_registers(cpus) {
        let value = get_attr(gic, group, attr)?;
        // Linux 4.9's VGICv2 does not export the active-priority stack.
        ensure!(
            group != DIST || !matches!(attr as u32, 0x300 | 0x304) || value == 0,
            "VGIC has an active interrupt; retry the snapshot"
        );
        regs.push((group, attr, value));
    }
    Ok(regs)
}

pub(super) fn restore_gic(gic: &DeviceFd, cpus: u8, saved: &[(u32, u64, u32)]) -> Result<()> {
    ensure!(
        gic_registers(cpus)
            .into_iter()
            .eq(saved.iter().map(|(g, a, _)| (*g, *a))),
        "invalid VGIC snapshot register set"
    );
    set_attr(gic, DIST, 0, 0)?;
    for cpu in 0..cpus {
        let base = u64::from(cpu) << 32;
        for offset in [0x180, 0x280, 0x380, 0xf10, 0xf14, 0xf18, 0xf1c] {
            set_attr(gic, DIST, base | offset, u32::MAX)?;
        }
    }
    for offset in [0x184, 0x284, 0x384] {
        set_attr(gic, DIST, offset, u32::MAX)?;
    }
    for &(group, attr, value) in &saved[1..] {
        set_attr(gic, group, attr, value)?;
    }
    set_attr(gic, DIST, 0, saved[0].2)
}

#[derive(Deserialize)]
pub(super) struct State {
    pub cpus: Vec<CpuState>,
    pub gic: Vec<(u32, u64, u32)>,
    pub uart: Uart,
    pub block: Transport,
    #[serde(default)]
    pub nics: Vec<SavedNic>,
    pub elapsed_ns: u64,
    pub wall_ns: u64,
}

#[derive(Deserialize)]
pub(super) struct SavedNic {
    pub mac: [u8; 6],
    pub transport: Transport,
}
