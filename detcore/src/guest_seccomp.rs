/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The guest's seccomp filters, which Detcore keeps and enforces itself.
//!
//! A guest that installs a seccomp filter (`seccomp(SECCOMP_SET_MODE_FILTER)`
//! or `prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER)`) gets it in Detcore's
//! record, never in the kernel: a filter in the kernel would also judge the
//! syscalls Detcore injects into the guest (`Guest::inject`), which it could
//! kill or refuse. Detcore runs the task's filters at each guest syscall's
//! entry, after the task's turn and before anything handles the call, as
//! Linux runs them at syscall entry (`__seccomp_filter`), and enforces the
//! verdict.
//!
//! Linux semantics followed, from kernel/seccomp.c at v6.12
//! (<https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/seccomp.c?h=v6.12>):
//!
//! - a program is validated as `bpf_check_classic` (net/core/filter.c) and
//!   `seccomp_check_filter` (seccomp.c:280) validate it, every failure
//!   `EINVAL` ([`Program::new`]);
//! - it runs over `struct seccomp_data` (`populate_seccomp_data`,
//!   seccomp.c:246) as the classic-to-eBPF conversion runs it: `A` and `X`
//!   start at 0, a division by a zero `X` returns 0, a shift by `X` uses its
//!   low five bits ([`Program::run`]);
//! - filters stack, newest first, and the first verdict with the lowest
//!   action (`ACTION_ONLY`, a signed compare) wins with its data
//!   (`seccomp_run_filters`, seccomp.c:406, [`run_filters`]);
//! - a fork or clone child inherits its creator's filters and
//!   `no_new_privs` (`copy_seccomp`, kernel/fork.c), and an `execve` keeps
//!   them; `SECCOMP_FILTER_FLAG_TSYNC` gives every live thread of the
//!   process the caller's filters, and its `no_new_privs`, unless one of
//!   them has filters that are not an ancestor of the caller's
//!   (`seccomp_can_sync_threads`, seccomp.c:490, `seccomp_sync_threads`,
//!   seccomp.c:597);
//! - a filter longer than `MAX_INSNS_PER_PATH` over the whole chain is
//!   `ENOMEM` (`seccomp_attach_filter`, seccomp.c:889).
//!
//! Determinism: a filter's verdict is a pure function of the program and of
//! the syscall's number, arguments, architecture and instruction pointer,
//! all of which are the guest's own state at the call's entry, and the
//! record changes only at guest syscalls (an install, a clone, an exec), in
//! the task's turn. Nothing here reads host time or host state, so a run
//! and its `--verify` pass reach the same verdicts.
//!
//! What is not modelled here, and how the guest learns it:
//! - `SECCOMP_SET_MODE_STRICT` is refused by name; so is a filter that asks
//!   for a user-notification listener (`SECCOMP_FILTER_FLAG_NEW_LISTENER`),
//!   though `SECCOMP_GET_NOTIF_SIZES` answers as Linux does;
//! - the `SECCOMP_RET_TRAP`, `SECCOMP_RET_KILL_THREAD` and
//!   `SECCOMP_RET_KILL_PROCESS` verdicts are refused by name when a filter
//!   returns them for a call (Detcore does not yet raise seccomp's SIGSYS),
//!   and `SECCOMP_GET_ACTION_AVAIL` does not offer them, nor
//!   `SECCOMP_RET_USER_NOTIF`, where Linux offers all four: a named
//!   divergence, which changes the fallback libseccomp takes;
//! - an `rt_sigreturn` never reaches the syscall callback on any backend, so
//!   a filter must allow it: one whose verdict for it is not `ALLOW` or
//!   `LOG`, or depends on its arguments, is refused by name at installation
//!   ([`Program::verdict_independent_of_arguments`]);
//! - the speculation mitigation a filter without
//!   `SECCOMP_FILTER_FLAG_SPEC_ALLOW` turns on (`arch_seccomp_spec_mitigate`)
//!   and the audit log `SECCOMP_FILTER_FLAG_LOG` asks for are not applied.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use reverie::Errno;
use reverie::Error;
use reverie::Guest;
use reverie::syscalls;
use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Sysno;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;

use crate::detlog;
use crate::record_or_replay::RecordOrReplay;
use crate::tool_local::Detcore;
use crate::types::DetPid;
use crate::types::DetTid;

/// `SECCOMP_MODE_DISABLED`, `SECCOMP_MODE_STRICT` and `SECCOMP_MODE_FILTER`
/// (include/uapi/linux/seccomp.h).
pub(crate) const SECCOMP_MODE_DISABLED: u32 = 0;
pub(crate) const SECCOMP_MODE_STRICT: u32 = 1;
pub(crate) const SECCOMP_MODE_FILTER: u32 = 2;

/// `seccomp(2)` operations.
pub(crate) const SECCOMP_SET_MODE_STRICT: u32 = 0;
pub(crate) const SECCOMP_SET_MODE_FILTER: u32 = 1;
pub(crate) const SECCOMP_GET_ACTION_AVAIL: u32 = 2;
pub(crate) const SECCOMP_GET_NOTIF_SIZES: u32 = 3;

/// `SECCOMP_SET_MODE_FILTER` flags.
pub(crate) const SECCOMP_FILTER_FLAG_TSYNC: u32 = 1 << 0;
pub(crate) const SECCOMP_FILTER_FLAG_LOG: u32 = 1 << 1;
pub(crate) const SECCOMP_FILTER_FLAG_SPEC_ALLOW: u32 = 1 << 2;
pub(crate) const SECCOMP_FILTER_FLAG_NEW_LISTENER: u32 = 1 << 3;
pub(crate) const SECCOMP_FILTER_FLAG_TSYNC_ESRCH: u32 = 1 << 4;
pub(crate) const SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV: u32 = 1 << 5;
/// `SECCOMP_FILTER_FLAG_MASK` (include/linux/seccomp.h).
pub(crate) const SECCOMP_FILTER_FLAG_MASK: u32 = SECCOMP_FILTER_FLAG_TSYNC
    | SECCOMP_FILTER_FLAG_LOG
    | SECCOMP_FILTER_FLAG_SPEC_ALLOW
    | SECCOMP_FILTER_FLAG_NEW_LISTENER
    | SECCOMP_FILTER_FLAG_TSYNC_ESRCH
    | SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV;

/// Filter return values (include/uapi/linux/seccomp.h).
pub(crate) const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
pub(crate) const SECCOMP_RET_KILL_THREAD: u32 = 0x0000_0000;
pub(crate) const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
pub(crate) const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
pub(crate) const SECCOMP_RET_USER_NOTIF: u32 = 0x7fc0_0000;
pub(crate) const SECCOMP_RET_TRACE: u32 = 0x7ff0_0000;
pub(crate) const SECCOMP_RET_LOG: u32 = 0x7ffc_0000;
pub(crate) const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_ACTION_FULL: u32 = 0xffff_0000;
const SECCOMP_RET_DATA: u32 = 0x0000_ffff;
/// `MAX_ERRNO` (include/linux/err.h): an `SECCOMP_RET_ERRNO` datum above it
/// is capped to it.
const MAX_ERRNO: u32 = 4095;

/// `BPF_MAXINSNS` (include/uapi/linux/bpf_common.h).
pub(crate) const BPF_MAXINSNS: usize = 4096;
/// `MAX_INSNS_PER_PATH` (seccomp.c:240): 256 KiB of `struct sock_filter`.
const MAX_INSNS_PER_PATH: usize = (1 << 18) / 8;
/// `BPF_MEMWORDS`: the scratch memory's words.
const BPF_MEMWORDS: u32 = 16;
/// `sizeof(struct seccomp_data)`.
const SECCOMP_DATA_SIZE: u32 = 64;
/// `sizeof(struct seccomp_notif)`: id, pid, flags and a `seccomp_data`.
const SECCOMP_NOTIF_SIZE: u16 = 80;
/// `sizeof(struct seccomp_notif_resp)`: id, val, error and flags.
const SECCOMP_NOTIF_RESP_SIZE: u16 = 24;

/// The architecture a syscall of this build's guests is made under
/// (`syscall_get_arch`): `AUDIT_ARCH_X86_64` or `AUDIT_ARCH_AARCH64`.
#[cfg(target_arch = "x86_64")]
pub(crate) const AUDIT_ARCH_NATIVE: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
pub(crate) const AUDIT_ARCH_NATIVE: u32 = 0xc000_00b7;

// Classic BPF opcodes (include/uapi/linux/filter.h, bpf_common.h), whole.
const LD_W_ABS: u16 = 0x20;
const LD_H_ABS: u16 = 0x28;
const LD_B_ABS: u16 = 0x30;
const LD_W_IND: u16 = 0x40;
const LD_H_IND: u16 = 0x48;
const LD_B_IND: u16 = 0x50;
const LD_W_LEN: u16 = 0x80;
const LD_IMM: u16 = 0x00;
const LD_MEM: u16 = 0x60;
const LDX_W_LEN: u16 = 0x81;
const LDX_B_MSH: u16 = 0xb1;
const LDX_IMM: u16 = 0x01;
const LDX_MEM: u16 = 0x61;
const ST: u16 = 0x02;
const STX: u16 = 0x03;
const ALU_ADD_K: u16 = 0x04;
const ALU_ADD_X: u16 = 0x0c;
const ALU_SUB_K: u16 = 0x14;
const ALU_SUB_X: u16 = 0x1c;
const ALU_MUL_K: u16 = 0x24;
const ALU_MUL_X: u16 = 0x2c;
const ALU_DIV_K: u16 = 0x34;
const ALU_DIV_X: u16 = 0x3c;
const ALU_OR_K: u16 = 0x44;
const ALU_OR_X: u16 = 0x4c;
const ALU_AND_K: u16 = 0x54;
const ALU_AND_X: u16 = 0x5c;
const ALU_LSH_K: u16 = 0x64;
const ALU_LSH_X: u16 = 0x6c;
const ALU_RSH_K: u16 = 0x74;
const ALU_RSH_X: u16 = 0x7c;
const ALU_NEG: u16 = 0x84;
const ALU_MOD_K: u16 = 0x94;
const ALU_MOD_X: u16 = 0x9c;
const ALU_XOR_K: u16 = 0xa4;
const ALU_XOR_X: u16 = 0xac;
const JMP_JA: u16 = 0x05;
const JMP_JEQ_K: u16 = 0x15;
const JMP_JEQ_X: u16 = 0x1d;
const JMP_JGT_K: u16 = 0x25;
const JMP_JGT_X: u16 = 0x2d;
const JMP_JGE_K: u16 = 0x35;
const JMP_JGE_X: u16 = 0x3d;
const JMP_JSET_K: u16 = 0x45;
const JMP_JSET_X: u16 = 0x4d;
const RET_K: u16 = 0x06;
const RET_A: u16 = 0x16;
const MISC_TAX: u16 = 0x07;
const MISC_TXA: u16 = 0x87;

/// One `struct sock_filter`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Instruction {
    pub(crate) code: u16,
    pub(crate) jt: u8,
    pub(crate) jf: u8,
    pub(crate) k: u32,
}

impl Instruction {
    /// The size of a `struct sock_filter` in guest memory.
    pub(crate) const SIZE: usize = 8;

    /// A `struct sock_filter` as the guest laid it out (native byte order).
    pub(crate) fn from_bytes(bytes: [u8; Self::SIZE]) -> Self {
        Self {
            code: u16::from_ne_bytes([bytes[0], bytes[1]]),
            jt: bytes[2],
            jf: bytes[3],
            k: u32::from_ne_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        }
    }

    /// `BPF_STMT(code, k)`.
    #[cfg(test)]
    pub(crate) const fn stmt(code: u16, k: u32) -> Self {
        Self {
            code,
            jt: 0,
            jf: 0,
            k,
        }
    }

    /// `BPF_JUMP(code, k, jt, jf)`.
    #[cfg(test)]
    pub(crate) const fn jump(code: u16, k: u32, jt: u8, jf: u8) -> Self {
        Self { code, jt, jf, k }
    }
}

/// `struct seccomp_data`: what a filter sees of a syscall at its entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SeccompData {
    pub(crate) nr: i32,
    pub(crate) arch: u32,
    pub(crate) instruction_pointer: u64,
    pub(crate) args: [u64; 6],
}

impl SeccompData {
    /// The structure's bytes in native byte order, which a filter's word
    /// loads read (the conversion makes `BPF_LD | BPF_W | BPF_ABS` a 32-bit
    /// load from the structure, net/core/filter.c `bpf_convert_filter`).
    fn bytes(&self) -> [u8; SECCOMP_DATA_SIZE as usize] {
        let mut bytes = [0_u8; SECCOMP_DATA_SIZE as usize];
        bytes[0..4].copy_from_slice(&self.nr.to_ne_bytes());
        bytes[4..8].copy_from_slice(&self.arch.to_ne_bytes());
        bytes[8..16].copy_from_slice(&self.instruction_pointer.to_ne_bytes());
        for (i, arg) in self.args.iter().enumerate() {
            bytes[16 + 8 * i..24 + 8 * i].copy_from_slice(&arg.to_ne_bytes());
        }
        bytes
    }
}

/// A classic-BPF program Linux accepts as a seccomp filter.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Program {
    instructions: Vec<Instruction>,
    /// Whether any load reads `instruction_pointer`, so its value is needed.
    reads_instruction_pointer: bool,
}

impl Program {
    /// Validates `instructions` as Linux validates a seccomp filter
    /// (`bpf_check_classic` with `chk_code_allowed` and
    /// `check_load_and_stores`, net/core/filter.c, then
    /// `seccomp_check_filter`, seccomp.c:280). Every failure is `EINVAL`.
    pub(crate) fn new(instructions: Vec<Instruction>) -> Result<Self, Errno> {
        let flen = instructions.len();
        if flen == 0 || flen > BPF_MAXINSNS {
            return Err(Errno::EINVAL);
        }
        for (pc, insn) in instructions.iter().enumerate() {
            let k = insn.k;
            let ok = match insn.code {
                // seccomp_check_filter: a 32-bit-aligned word of the data.
                LD_W_ABS => k < SECCOMP_DATA_SIZE && k & 3 == 0,
                LD_W_LEN | LDX_W_LEN | LD_IMM | LDX_IMM | MISC_TAX | MISC_TXA | RET_K | RET_A => {
                    true
                }
                ALU_ADD_K | ALU_ADD_X | ALU_SUB_K | ALU_SUB_X | ALU_MUL_K | ALU_MUL_X
                | ALU_DIV_X | ALU_OR_K | ALU_OR_X | ALU_AND_K | ALU_AND_X | ALU_LSH_X
                | ALU_RSH_X | ALU_NEG | ALU_XOR_K | ALU_XOR_X => true,
                // bpf_check_classic: no division by a zero constant, no shift
                // of 32 or more.
                ALU_DIV_K => k != 0,
                ALU_LSH_K | ALU_RSH_K => k < 32,
                LD_MEM | LDX_MEM | ST | STX => k < BPF_MEMWORDS,
                JMP_JA => u64::from(k) < (flen - pc - 1) as u64,
                JMP_JEQ_K | JMP_JEQ_X | JMP_JGT_K | JMP_JGT_X | JMP_JGE_K | JMP_JGE_X
                | JMP_JSET_K | JMP_JSET_X => {
                    pc + usize::from(insn.jt) + 1 < flen && pc + usize::from(insn.jf) + 1 < flen
                }
                // Classic BPF admits these, seccomp_check_filter does not.
                ALU_MOD_K | ALU_MOD_X | LD_H_ABS | LD_B_ABS | LD_W_IND | LD_H_IND | LD_B_IND
                | LDX_B_MSH => false,
                _ => false,
            };
            if !ok {
                return Err(Errno::EINVAL);
            }
        }
        // The last instruction returns.
        if !matches!(instructions[flen - 1].code, RET_K | RET_A) {
            return Err(Errno::EINVAL);
        }
        check_load_and_stores(&instructions)?;
        let reads_instruction_pointer = instructions
            .iter()
            .any(|insn| insn.code == LD_W_ABS && (insn.k == 8 || insn.k == 12));
        Ok(Self {
            instructions,
            reads_instruction_pointer,
        })
    }

    /// The number of instructions.
    pub(crate) fn len(&self) -> usize {
        self.instructions.len()
    }

    /// Whether the program reads the syscall's instruction pointer.
    pub(crate) fn reads_instruction_pointer(&self) -> bool {
        self.reads_instruction_pointer
    }

    /// The program's return value for `data`. Validation makes every path
    /// end at a return inside the program, so the fallbacks below are never
    /// reached; were one reached, the verdict kills, as the kernel's own
    /// fallback does (`seccomp_run_filters`).
    pub(crate) fn run(&self, data: &SeccompData) -> u32 {
        let bytes = data.bytes();
        let word = |k: u32| {
            let k = k as usize;
            u32::from_ne_bytes([bytes[k], bytes[k + 1], bytes[k + 2], bytes[k + 3]])
        };
        let (mut a, mut x) = (0_u32, 0_u32);
        let mut mem = [0_u32; BPF_MEMWORDS as usize];
        let mut pc = 0_usize;
        while let Some(insn) = self.instructions.get(pc) {
            pc += 1;
            let k = insn.k;
            let branch = |taken: bool| usize::from(if taken { insn.jt } else { insn.jf });
            match insn.code {
                LD_W_ABS => a = word(k),
                LD_W_LEN => a = SECCOMP_DATA_SIZE,
                LDX_W_LEN => x = SECCOMP_DATA_SIZE,
                LD_IMM => a = k,
                LDX_IMM => x = k,
                LD_MEM => a = mem[k as usize],
                LDX_MEM => x = mem[k as usize],
                ST => mem[k as usize] = a,
                STX => mem[k as usize] = x,
                MISC_TAX => x = a,
                MISC_TXA => a = x,
                ALU_ADD_K => a = a.wrapping_add(k),
                ALU_ADD_X => a = a.wrapping_add(x),
                ALU_SUB_K => a = a.wrapping_sub(k),
                ALU_SUB_X => a = a.wrapping_sub(x),
                ALU_MUL_K => a = a.wrapping_mul(k),
                ALU_MUL_X => a = a.wrapping_mul(x),
                ALU_DIV_K => a /= k,
                // "For cBPF programs, this was always return 0"
                // (bpf_convert_filter).
                ALU_DIV_X if x == 0 => return 0,
                ALU_DIV_X => a /= x,
                ALU_OR_K => a |= k,
                ALU_OR_X => a |= x,
                ALU_AND_K => a &= k,
                ALU_AND_X => a &= x,
                ALU_XOR_K => a ^= k,
                ALU_XOR_X => a ^= x,
                ALU_LSH_K => a <<= k,
                ALU_LSH_X => a <<= x & 31,
                ALU_RSH_K => a >>= k,
                ALU_RSH_X => a >>= x & 31,
                ALU_NEG => a = a.wrapping_neg(),
                JMP_JA => pc += k as usize,
                JMP_JEQ_K => pc += branch(a == k),
                JMP_JEQ_X => pc += branch(a == x),
                JMP_JGT_K => pc += branch(a > k),
                JMP_JGT_X => pc += branch(a > x),
                JMP_JGE_K => pc += branch(a >= k),
                JMP_JGE_X => pc += branch(a >= x),
                JMP_JSET_K => pc += branch(a & k != 0),
                JMP_JSET_X => pc += branch(a & x != 0),
                RET_K => return k,
                RET_A => return a,
                _ => return SECCOMP_RET_KILL_PROCESS,
            }
        }
        SECCOMP_RET_KILL_PROCESS
    }

    /// The program's return value for syscall `nr` under `arch` if it is
    /// the same whatever the call's arguments and instruction pointer, and
    /// `None` if it may depend on them: the program runs with those bytes
    /// unknown, and any load of one, or any step on a value made from one,
    /// gives up.
    pub(crate) fn verdict_independent_of_arguments(&self, nr: i32, arch: u32) -> Option<u32> {
        // Each value is known (`Some`) or made from an unknown byte (`None`).
        let known = |k: u32| match k {
            0 => Some(nr as u32),
            4 => Some(arch),
            _ => None,
        };
        let (mut a, mut x) = (Some(0_u32), Some(0_u32));
        let mut mem = [Some(0_u32); BPF_MEMWORDS as usize];
        let mut pc = 0_usize;
        while let Some(insn) = self.instructions.get(pc) {
            pc += 1;
            let k = insn.k;
            let branch = |taken: bool| usize::from(if taken { insn.jt } else { insn.jf });
            let alu = |a: Option<u32>, operand: Option<u32>, op: fn(u32, u32) -> u32| {
                Some(op(a?, operand?))
            };
            match insn.code {
                LD_W_ABS => a = known(k),
                LD_W_LEN => a = Some(SECCOMP_DATA_SIZE),
                LDX_W_LEN => x = Some(SECCOMP_DATA_SIZE),
                LD_IMM => a = Some(k),
                LDX_IMM => x = Some(k),
                LD_MEM => a = mem[k as usize],
                LDX_MEM => x = mem[k as usize],
                ST => mem[k as usize] = a,
                STX => mem[k as usize] = x,
                MISC_TAX => x = a,
                MISC_TXA => a = x,
                ALU_ADD_K => a = alu(a, Some(k), u32::wrapping_add),
                ALU_ADD_X => a = alu(a, x, u32::wrapping_add),
                ALU_SUB_K => a = alu(a, Some(k), u32::wrapping_sub),
                ALU_SUB_X => a = alu(a, x, u32::wrapping_sub),
                ALU_MUL_K => a = alu(a, Some(k), u32::wrapping_mul),
                ALU_MUL_X => a = alu(a, x, u32::wrapping_mul),
                ALU_DIV_K => a = alu(a, Some(k), |a, k| a / k),
                ALU_DIV_X => match x? {
                    0 => return Some(0),
                    divisor => a = Some(a? / divisor),
                },
                ALU_OR_K => a = alu(a, Some(k), |a, b| a | b),
                ALU_OR_X => a = alu(a, x, |a, b| a | b),
                ALU_AND_K => a = alu(a, Some(k), |a, b| a & b),
                ALU_AND_X => a = alu(a, x, |a, b| a & b),
                ALU_XOR_K => a = alu(a, Some(k), |a, b| a ^ b),
                ALU_XOR_X => a = alu(a, x, |a, b| a ^ b),
                ALU_LSH_K => a = alu(a, Some(k), |a, b| a << b),
                ALU_LSH_X => a = alu(a, x, |a, b| a << (b & 31)),
                ALU_RSH_K => a = alu(a, Some(k), |a, b| a >> b),
                ALU_RSH_X => a = alu(a, x, |a, b| a >> (b & 31)),
                ALU_NEG => a = a.map(u32::wrapping_neg),
                JMP_JA => pc += k as usize,
                JMP_JEQ_K => pc += branch(a? == k),
                JMP_JEQ_X => pc += branch(a? == x?),
                JMP_JGT_K => pc += branch(a? > k),
                JMP_JGT_X => pc += branch(a? > x?),
                JMP_JGE_K => pc += branch(a? >= k),
                JMP_JGE_X => pc += branch(a? >= x?),
                JMP_JSET_K => pc += branch(a? & k != 0),
                JMP_JSET_X => pc += branch(a? & x? != 0),
                RET_K => return Some(k),
                RET_A => return a,
                _ => return None,
            }
        }
        None
    }
}

/// `check_load_and_stores` (net/core/filter.c): no path reads a scratch
/// word it has not written.
fn check_load_and_stores(instructions: &[Instruction]) -> Result<(), Errno> {
    let flen = instructions.len();
    let mut masks = vec![u16::MAX; flen];
    let mut memvalid: u16 = 0;
    for (pc, insn) in instructions.iter().enumerate() {
        memvalid &= masks[pc];
        match insn.code {
            ST | STX => memvalid |= 1 << insn.k,
            LD_MEM | LDX_MEM => {
                if memvalid & (1 << insn.k) == 0 {
                    return Err(Errno::EINVAL);
                }
            }
            JMP_JA => {
                masks[pc + 1 + insn.k as usize] &= memvalid;
                memvalid = u16::MAX;
            }
            JMP_JEQ_K | JMP_JEQ_X | JMP_JGT_K | JMP_JGT_X | JMP_JGE_K | JMP_JGE_X | JMP_JSET_K
            | JMP_JSET_X => {
                masks[pc + 1 + usize::from(insn.jt)] &= memvalid;
                masks[pc + 1 + usize::from(insn.jf)] &= memvalid;
                memvalid = u16::MAX;
            }
            _ => {}
        }
    }
    Ok(())
}

/// One installed filter, with the filters installed before it.
#[derive(Debug)]
pub(crate) struct Filter {
    program: Program,
    prev: Option<Arc<Filter>>,
    /// The filters of the chain through this one: the task's
    /// `Seccomp_filters` (`seccomp.filter_count`).
    count: u32,
    /// What `seccomp_attach_filter` charges the chain through this one
    /// against `MAX_INSNS_PER_PATH`: each filter's length plus 4.
    path_cost: usize,
    /// Whether some filter of the chain through this one reads the
    /// instruction pointer.
    reads_instruction_pointer: bool,
}

impl Filter {
    /// The filters of the chain through this one.
    pub(crate) fn count(&self) -> u32 {
        self.count
    }

    /// Whether running the chain needs the syscall's instruction pointer.
    pub(crate) fn reads_instruction_pointer(&self) -> bool {
        self.reads_instruction_pointer
    }

    /// The filters of the chain, newest first.
    fn chain(self: &Arc<Self>) -> impl Iterator<Item = &Arc<Filter>> {
        std::iter::successors(Some(self), |filter| filter.prev.as_ref())
    }
}

/// `ACTION_ONLY`: the action of a return value, compared signed, so
/// `SECCOMP_RET_KILL_PROCESS` is the lowest (seccomp.c).
fn action_only(ret: u32) -> i32 {
    (ret & SECCOMP_RET_ACTION_FULL) as i32
}

/// The return value of a task's filters for `data`: every filter runs,
/// newest first, and the first return value with the lowest action wins,
/// with its data (`seccomp_run_filters`, seccomp.c:406).
pub(crate) fn run_filters(filters: &Arc<Filter>, data: &SeccompData) -> u32 {
    let mut ret = SECCOMP_RET_ALLOW;
    for filter in filters.chain() {
        let current = filter.program.run(data);
        if action_only(current) < action_only(ret) {
            ret = current;
        }
    }
    ret
}

/// `is_ancestor` (seccomp.c): whether `parent` is `child` or a filter
/// installed before it; no filter is everyone's ancestor.
fn is_ancestor(parent: Option<&Arc<Filter>>, child: Option<&Arc<Filter>>) -> bool {
    match parent {
        None => true,
        Some(parent) => child.is_some_and(|child| child.chain().any(|f| Arc::ptr_eq(f, parent))),
    }
}

/// What `__seccomp_filter` (seccomp.c:1216) does with a filter's return
/// value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// `SECCOMP_RET_ALLOW`: the call runs.
    Allow,
    /// `SECCOMP_RET_LOG`: the call runs, after an audit record.
    Log,
    /// `SECCOMP_RET_ERRNO`: the call is skipped and returns minus its datum,
    /// capped at `MAX_ERRNO` (0 returns 0).
    Errno(u32),
    /// `SECCOMP_RET_TRAP`: the call is skipped and the task gets SIGSYS with
    /// the datum as `si_errno`.
    Trap(u32),
    /// `SECCOMP_RET_TRACE`: the call goes to a tracer, or with none fails
    /// with `ENOSYS`.
    Trace(u32),
    /// `SECCOMP_RET_USER_NOTIF`: the call goes to the filter's listener, or
    /// with none fails with `ENOSYS`.
    UserNotif,
    /// `SECCOMP_RET_KILL_THREAD`: the thread dies of SIGSYS, the process
    /// with it if it is the last thread.
    KillThread,
    /// `SECCOMP_RET_KILL_PROCESS`, and any action Linux does not know: the
    /// process dies of SIGSYS, dumping core.
    KillProcess,
}

impl Verdict {
    /// The verdict of return value `ret`.
    pub(crate) fn of(ret: u32) -> Self {
        let data = ret & SECCOMP_RET_DATA;
        match ret & SECCOMP_RET_ACTION_FULL {
            SECCOMP_RET_ALLOW => Self::Allow,
            SECCOMP_RET_LOG => Self::Log,
            SECCOMP_RET_ERRNO => Self::Errno(data.min(MAX_ERRNO)),
            SECCOMP_RET_TRAP => Self::Trap(data),
            SECCOMP_RET_TRACE => Self::Trace(data),
            SECCOMP_RET_USER_NOTIF => Self::UserNotif,
            SECCOMP_RET_KILL_THREAD => Self::KillThread,
            _ => Self::KillProcess,
        }
    }

    /// Whether the call runs.
    pub(crate) fn allows(self) -> bool {
        matches!(self, Self::Allow | Self::Log)
    }
}

/// Whether `SECCOMP_GET_ACTION_AVAIL` reports `action` (seccomp.c:2025):
/// the actions Linux knows, less those Detcore refuses by name when a filter
/// returns them (`SECCOMP_RET_TRAP`, `SECCOMP_RET_KILL_PROCESS` and
/// `SECCOMP_RET_KILL_THREAD`) or can never give effect to
/// (`SECCOMP_RET_USER_NOTIF`, which needs a listener).
pub(crate) fn action_available(action: u32) -> bool {
    matches!(
        action,
        SECCOMP_RET_ERRNO | SECCOMP_RET_TRACE | SECCOMP_RET_LOG | SECCOMP_RET_ALLOW
    )
}

/// One task's seccomp state: Linux's `task_struct::seccomp` and its
/// `no_new_privs` bit.
#[derive(Clone, Debug)]
pub(crate) struct TaskSeccomp {
    /// The process (thread group) of the task.
    process: DetPid,
    /// Its filters, newest first; none is `SECCOMP_MODE_DISABLED`.
    filters: Option<Arc<Filter>>,
    /// `no_new_privs` (`PR_SET_NO_NEW_PRIVS`).
    no_new_privs: bool,
}

impl TaskSeccomp {
    fn new(process: DetPid) -> Self {
        Self {
            process,
            filters: None,
            no_new_privs: false,
        }
    }
}

/// Why an installation failed, as `seccomp_set_mode_filter` fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InstallError {
    /// An errno for the guest.
    Errno(Errno),
    /// `SECCOMP_FILTER_FLAG_TSYNC` without `SECCOMP_FILTER_FLAG_TSYNC_ESRCH`
    /// failed: the call returns the thread ID of the first thread that could
    /// not be synchronized (`seccomp_can_sync_threads`).
    Unsynchronizable(DetTid),
}

/// The seccomp state of every task of the run, shared by all of them as the
/// run's record of live tasks is (`tool_local::LiveTasks`), and keyed by
/// thread ID. A task's entry is made at the clone that makes it, from its
/// creator's (`inherit`), changes at its own installs and at a sibling's
/// TSYNC, and moves to the leader's ID at a nonleader exec (`at_exec`); each
/// change is at a guest syscall, in turn order.
#[derive(Debug, Default)]
pub(crate) struct GuestSeccomp {
    /// 0 while no task of the run has a filter; bumped at every change of a
    /// task's filters, so a task's cached chain (`FilterCache`) is refreshed
    /// only after one.
    generation: AtomicU64,
    tasks: Mutex<BTreeMap<DetTid, TaskSeccomp>>,
    /// Set where this record was not carried here: a thread state read back
    /// from its serialized form, which holds no filters, with whether the
    /// record it was serialized from held one (`Some(true)`: they are lost).
    read_back: Option<bool>,
}

/// A task's own chain as of a generation of the record.
#[derive(Clone, Debug, Default)]
pub(crate) struct FilterCache {
    generation: u64,
    filters: Option<Arc<Filter>>,
}

/// What a syscall's entry must do about the calling task's filters.
#[derive(Debug)]
pub(crate) enum EntryCheck {
    /// Run these filters over the call.
    Run(Arc<Filter>),
    /// The task's state was read back from its serialized form, which
    /// carries no filters, from a record that held some: refuse by name.
    Lost,
}

impl GuestSeccomp {
    /// The record of a run whose first task, `tid`, leads process `pid`.
    pub(crate) fn of_first_task(tid: DetTid, pid: DetPid) -> Arc<Self> {
        Arc::new(Self {
            tasks: Mutex::new(BTreeMap::from([(tid, TaskSeccomp::new(pid))])),
            ..Self::default()
        })
    }

    /// The record of a thread state read back from its serialized form,
    /// from a record that held filters (`lost`) or none.
    fn read_back(lost: bool) -> Arc<Self> {
        Arc::new(Self {
            read_back: Some(lost),
            ..Self::default()
        })
    }

    /// The default of a thread state read back from a form with no record.
    pub(crate) fn unknown() -> Arc<Self> {
        Self::read_back(false)
    }

    /// Whether this record was read back rather than carried, so it cannot
    /// hold a filter a task installs.
    pub(crate) fn is_read_back(&self) -> bool {
        self.read_back.is_some()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<DetTid, TaskSeccomp>> {
        self.tasks.lock().expect("guest seccomp record poisoned")
    }

    fn changed(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// `child`, a task of process `process` that `parent`'s clone makes,
    /// starts with `parent`'s filters and `no_new_privs` (`copy_seccomp`).
    pub(crate) fn inherit(&self, parent: DetTid, child: DetTid, process: DetPid) {
        let mut tasks = self.lock();
        let entry = match tasks.get(&parent) {
            Some(state) => TaskSeccomp {
                process,
                ..state.clone()
            },
            None => TaskSeccomp::new(process),
        };
        tasks.insert(child, entry);
    }

    /// After an exec by `former`, now `current` (the leader's ID after a
    /// nonleader exec): the other threads of its process are gone, and it
    /// keeps its filters and `no_new_privs`.
    pub(crate) fn at_exec(&self, former: DetTid, current: DetTid) {
        let mut tasks = self.lock();
        let Some(state) = tasks.remove(&former) else {
            return;
        };
        let process = state.process;
        tasks.retain(|_, other| other.process != process);
        tasks.insert(current, state);
    }

    /// The fast check at a syscall's entry: one atomic load while no task of
    /// the run has a filter, and the task's cached chain until the record
    /// changes.
    pub(crate) fn entry_check(&self, tid: DetTid, cache: &mut FilterCache) -> Option<EntryCheck> {
        if self.read_back == Some(true) {
            return Some(EntryCheck::Lost);
        }
        let generation = self.generation.load(Ordering::Acquire);
        if generation == 0 {
            return None;
        }
        if cache.generation != generation {
            *cache = FilterCache {
                generation,
                filters: self
                    .lock()
                    .get(&tid)
                    .and_then(|state| state.filters.clone()),
            };
        }
        cache.filters.clone().map(EntryCheck::Run)
    }

    /// The task's filters.
    pub(crate) fn filters(&self, tid: DetTid) -> Option<Arc<Filter>> {
        self.lock()
            .get(&tid)
            .and_then(|state| state.filters.clone())
    }

    /// The task's `no_new_privs`.
    pub(crate) fn no_new_privs(&self, tid: DetTid) -> bool {
        self.lock()
            .get(&tid)
            .is_some_and(|state| state.no_new_privs)
    }

    /// `PR_SET_NO_NEW_PRIVS` for the task; it is never cleared.
    pub(crate) fn set_no_new_privs(&self, tid: DetTid, process: DetPid) {
        self.lock()
            .entry(tid)
            .or_insert_with(|| TaskSeccomp::new(process))
            .no_new_privs = true;
    }

    /// What the task's `status` shows: `NoNewPrivs`, the number of its
    /// filters, or `None` for a task the record does not know.
    pub(crate) fn status(&self, tid: DetTid) -> Option<(bool, u32)> {
        self.lock().get(&tid).map(|state| {
            (
                state.no_new_privs,
                state.filters.as_ref().map_or(0, |filters| filters.count()),
            )
        })
    }

    /// Attaches `program` to `tid`'s filters as `seccomp_set_mode_filter`
    /// does past its argument checks (seccomp.c:1919): the chain's length
    /// limit, then for `SECCOMP_FILTER_FLAG_TSYNC` the check that every live
    /// thread of the process (`live`, the others it names) can be
    /// synchronized, then the attach, and the synchronization.
    pub(crate) fn install(
        &self,
        tid: DetTid,
        process: DetPid,
        program: Program,
        flags: u32,
        live: impl Fn(DetTid) -> bool,
    ) -> Result<(), InstallError> {
        let mut tasks = self.lock();
        let caller = tasks
            .entry(tid)
            .or_insert_with(|| TaskSeccomp::new(process))
            .clone();
        let prev = caller.filters.clone();
        // seccomp_attach_filter: the whole chain, 4 instructions a filter
        // more, within MAX_INSNS_PER_PATH.
        let prev_cost = prev.as_ref().map_or(0, |filter| filter.path_cost);
        if program.len() + prev_cost > MAX_INSNS_PER_PATH {
            return Err(InstallError::Errno(Errno::ENOMEM));
        }
        let tsync = flags & SECCOMP_FILTER_FLAG_TSYNC != 0;
        // The other live threads of the process, for TSYNC.
        let siblings: Vec<DetTid> = if tsync {
            tasks
                .iter()
                .filter(|(other, state)| {
                    **other != tid && state.process == caller.process && live(**other)
                })
                .map(|(other, _)| *other)
                .collect()
        } else {
            Vec::new()
        };
        if tsync {
            // seccomp_can_sync_threads: a thread with no filter, or one whose
            // filters are an ancestor of the caller's, can take the caller's.
            if let Some(first) = siblings.iter().find(|other| {
                let theirs = tasks[*other].filters.as_ref();
                !(theirs.is_none() || is_ancestor(theirs, prev.as_ref()))
            }) {
                return Err(if flags & SECCOMP_FILTER_FLAG_TSYNC_ESRCH != 0 {
                    InstallError::Errno(Errno::ESRCH)
                } else {
                    InstallError::Unsynchronizable(*first)
                });
            }
        }
        let filter = Arc::new(Filter {
            count: prev.as_ref().map_or(0, |filter| filter.count) + 1,
            path_cost: program.len() + 4 + prev_cost,
            reads_instruction_pointer: program.reads_instruction_pointer()
                || prev
                    .as_ref()
                    .is_some_and(|filter| filter.reads_instruction_pointer),
            program,
            prev,
        });
        tasks.get_mut(&tid).expect("inserted above").filters = Some(Arc::clone(&filter));
        if tsync {
            // seccomp_sync_threads: the caller's chain, and its
            // no_new_privs.
            for other in siblings {
                let state = tasks.get_mut(&other).expect("listed above");
                state.filters = Some(Arc::clone(&filter));
                state.no_new_privs |= caller.no_new_privs;
            }
        }
        drop(tasks);
        self.changed();
        Ok(())
    }
}

/// The serialized form of a thread state's record: whether the record held
/// a filter, so that one read back from it refuses rather than runs on with
/// its filters dropped (`EntryCheck::Lost`).
pub(crate) mod serde_record {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        record: &Arc<GuestSeccomp>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let held = record.generation.load(Ordering::Acquire) != 0 || record.read_back == Some(true);
        held.serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Arc<GuestSeccomp>, D::Error> {
        Ok(GuestSeccomp::read_back(bool::deserialize(deserializer)?))
    }
}

/// `CAP_SYS_ADMIN`'s bit in a capability set.
const CAP_SYS_ADMIN: u32 = 21;

/// The checks `do_seccomp` (seccomp.c:2064) and `seccomp_set_mode_filter`
/// (seccomp.c:1919) make of an operation before they read guest memory, in
/// their order: an unknown operation or flag, a combination of flags Linux
/// refuses, and arguments a copy from user memory would fault on (`NULL`).
fn seccomp_precheck(op: u32, flags: u32, has_args: bool) -> Result<(), Errno> {
    match op {
        SECCOMP_SET_MODE_STRICT => {
            if flags != 0 || has_args {
                return Err(Errno::EINVAL);
            }
        }
        SECCOMP_SET_MODE_FILTER => {
            if flags & !SECCOMP_FILTER_FLAG_MASK != 0 {
                return Err(Errno::EINVAL);
            }
            if flags & SECCOMP_FILTER_FLAG_TSYNC != 0
                && flags & SECCOMP_FILTER_FLAG_NEW_LISTENER != 0
                && flags & SECCOMP_FILTER_FLAG_TSYNC_ESRCH == 0
            {
                return Err(Errno::EINVAL);
            }
            if flags & SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV != 0
                && flags & SECCOMP_FILTER_FLAG_NEW_LISTENER == 0
            {
                return Err(Errno::EINVAL);
            }
            if !has_args {
                return Err(Errno::EFAULT);
            }
        }
        SECCOMP_GET_ACTION_AVAIL | SECCOMP_GET_NOTIF_SIZES => {
            if flags != 0 {
                return Err(Errno::EINVAL);
            }
            if !has_args {
                return Err(Errno::EFAULT);
            }
        }
        _ => return Err(Errno::EINVAL),
    }
    Ok(())
}

/// Reads `buf.len()` bytes of guest memory at `address`, or `EFAULT`, as
/// `copy_from_user` fails.
fn read_guest<M: MemoryAccess>(memory: &M, address: u64, buf: &mut [u8]) -> Result<(), Errno> {
    let address = usize::try_from(address)
        .ok()
        .and_then(Addr::<u8>::from_raw)
        .ok_or(Errno::EFAULT)?;
    memory.read_exact(address, buf).map_err(|_| Errno::EFAULT)
}

impl<T: RecordOrReplay> Detcore<T> {
    /// The capability decision point: why this run cannot keep and enforce a
    /// guest's seccomp filters, or `None` when it can. Detcore must see every
    /// guest syscall at its entry, which the default subscription gives
    /// (`Tool::subscriptions`, all syscalls) and `--passthru-opt` and
    /// `--untrap-passthrough-syscalls` take away; and the task's record must
    /// be carried in memory, not read back from a serialized thread state
    /// that cannot hold it. Decided from the run's configuration and the
    /// record, never from which backend runs.
    fn guest_seccomp_refusal(&self, record: &GuestSeccomp) -> Option<&'static str> {
        if self.cfg.passthru_opt {
            Some(
                "this run's --passthru-opt lets most syscalls bypass Detcore, which could not \
                 apply a seccomp filter to them",
            )
        } else if self.cfg.untrap_passthrough_syscalls {
            Some(
                "this run's --untrap-passthrough-syscalls lets some syscalls bypass Detcore, \
                 which could not apply a seccomp filter to them",
            )
        } else if record.is_read_back() {
            Some(
                "this backend carries Detcore's thread state in a serialized form, which holds \
                 no seccomp filters",
            )
        } else {
            None
        }
    }

    /// A named refusal for a seccomp operation or verdict Detcore does not
    /// model: the reason on stderr and in the log, then the
    /// unsupported-operation policy, which ends a fail-closed run and
    /// otherwise gives the guest `fallback`.
    async fn refuse_guest_seccomp<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        fallback: Errno,
        reason: &str,
    ) -> Result<i64, Error> {
        let dettid = guest.thread_state().dettid;
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!("[dtid {dettid}] {sysno}: {reason}"),
        );
        self.refuse_unserviceable_operation_because(guest, sysno, fallback, reason)
            .await
    }

    /// The task's seccomp mode, as `PR_GET_SECCOMP` and `status` give it: a
    /// filter of its own, or one Hermit inherited from whatever started it
    /// (`Config::inherited_seccomp`), is filter mode. `None` where the
    /// inherited state is unknown and the task has no filter of its own.
    fn guest_seccomp_mode(&self, has_filters: bool) -> Option<u32> {
        use detcore_model::config::InheritedSeccomp;
        match self.cfg.inherited_seccomp {
            InheritedSeccomp::Strict => Some(SECCOMP_MODE_STRICT),
            InheritedSeccomp::Filter(_) => Some(SECCOMP_MODE_FILTER),
            _ if has_filters => Some(SECCOMP_MODE_FILTER),
            InheritedSeccomp::Disabled => Some(SECCOMP_MODE_DISABLED),
            InheritedSeccomp::Unknown => None,
        }
    }

    /// What a `status` file shows of task `tid` (`proc_pid_status`,
    /// fs/proc/array.c): `NoNewPrivs`, and where they are known `Seccomp`
    /// and `Seccomp_filters`, from the record and the filters Hermit
    /// inherited, never the backend's own interception filter. `None` for a
    /// task the record does not know.
    pub(crate) fn guest_seccomp_status(
        &self,
        record: &GuestSeccomp,
        tid: DetTid,
    ) -> Option<StatusView> {
        use detcore_model::config::InheritedSeccomp;
        let (no_new_privs, own) = record.status(tid)?;
        let inherited = match self.cfg.inherited_seccomp {
            InheritedSeccomp::Disabled => Some(0),
            InheritedSeccomp::Filter(count) => count,
            InheritedSeccomp::Strict | InheritedSeccomp::Unknown => None,
        };
        Some(StatusView {
            no_new_privs,
            mode: self.guest_seccomp_mode(own > 0),
            filters: inherited.map(|inherited| inherited + own),
        })
    }

    /// `seccomp(2)`.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-874): Detcore keeps and enforces guest filters
    // (`guest_seccomp`).
    pub async fn handle_seccomp<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Seccomp,
    ) -> Result<i64, Error> {
        let (op, flags) = (call.op(), call.flags());
        let args = call.args().map(|args| args.as_raw() as u64);
        seccomp_precheck(op, flags, args.is_some())?;
        match op {
            SECCOMP_SET_MODE_STRICT => self.guest_seccomp_set_mode_strict(guest).await,
            SECCOMP_SET_MODE_FILTER => {
                self.guest_seccomp_set_mode_filter(guest, Sysno::seccomp, flags, args)
                    .await
            }
            SECCOMP_GET_ACTION_AVAIL => {
                let mut action = [0_u8; 4];
                read_guest(&guest.memory(), args.unwrap_or(0), &mut action)?;
                if action_available(u32::from_ne_bytes(action)) {
                    Ok(0)
                } else {
                    Err(Errno::EOPNOTSUPP.into())
                }
            }
            // seccomp_get_notif_sizes (seccomp.c:2049) answers whether or not
            // a listener could exist: the sizes of struct seccomp_notif,
            // seccomp_notif_resp and seccomp_data, as three u16s.
            _ => {
                let mut sizes = [0_u8; 6];
                sizes[0..2].copy_from_slice(&SECCOMP_NOTIF_SIZE.to_ne_bytes());
                sizes[2..4].copy_from_slice(&SECCOMP_NOTIF_RESP_SIZE.to_ne_bytes());
                sizes[4..6].copy_from_slice(&(SECCOMP_DATA_SIZE as u16).to_ne_bytes());
                let address = usize::try_from(args.unwrap_or(0))
                    .ok()
                    .and_then(AddrMut::<u8>::from_raw)
                    .ok_or(Errno::EFAULT)?;
                guest
                    .memory()
                    .write_exact(address, &sizes)
                    .map_err(|_| Errno::EFAULT)?;
                Ok(0)
            }
        }
    }

    /// `prctl(PR_SET_SECCOMP)`, `prctl(PR_GET_SECCOMP)`,
    /// `prctl(PR_SET_NO_NEW_PRIVS)` and `prctl(PR_GET_NO_NEW_PRIVS)`
    /// (kernel/sys.c, `prctl_set_seccomp`, seccomp.c:2102).
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-874): Detcore keeps and enforces guest filters
    // and no_new_privs (`guest_seccomp`).
    pub(crate) async fn handle_prctl_seccomp<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Prctl,
    ) -> Result<i64, Error> {
        let dettid = guest.thread_state().dettid;
        let record = Arc::clone(&guest.thread_state().guest_seccomp);
        match call.option() {
            libc::PR_SET_SECCOMP => match call.arg2() {
                // Through prctl, strict mode ignores the filter argument.
                arg if arg == u64::from(SECCOMP_MODE_STRICT) => {
                    self.guest_seccomp_set_mode_strict(guest).await
                }
                arg if arg == u64::from(SECCOMP_MODE_FILTER) => {
                    let filter = Some(call.arg3()).filter(|address| *address != 0);
                    seccomp_precheck(SECCOMP_SET_MODE_FILTER, 0, filter.is_some())?;
                    self.guest_seccomp_set_mode_filter(guest, Sysno::prctl, 0, filter)
                        .await
                }
                _ => Err(Errno::EINVAL.into()),
            },
            libc::PR_GET_SECCOMP => {
                let has_filters = record.filters(dettid).is_some();
                match self.guest_seccomp_mode(has_filters) {
                    Some(mode) => Ok(i64::from(mode)),
                    None => {
                        self.refuse_guest_seccomp(
                            guest,
                            Sysno::prctl,
                            Errno::ENOSYS,
                            "PR_GET_SECCOMP: whether Hermit inherited a seccomp filter is unknown",
                        )
                        .await
                    }
                }
            }
            libc::PR_SET_NO_NEW_PRIVS => {
                if call.arg2() != 1 || call.arg3() != 0 || call.arg4() != 0 || call.arg5() != 0 {
                    return Err(Errno::EINVAL.into());
                }
                // The kernel's bit too, so an exec of a set-ID file gains no
                // privilege on any backend; Detcore's record answers the
                // guest's queries.
                self.passthrough(guest, call.into()).await?;
                let process = guest.thread_state().detpid.unwrap_or(dettid);
                record.set_no_new_privs(dettid, process);
                Ok(0)
            }
            libc::PR_GET_NO_NEW_PRIVS => {
                if call.arg2() != 0 || call.arg3() != 0 || call.arg4() != 0 || call.arg5() != 0 {
                    return Err(Errno::EINVAL.into());
                }
                Ok(i64::from(record.no_new_privs(dettid)))
            }
            _ => Err(Errno::EINVAL.into()),
        }
    }

    /// `SECCOMP_SET_MODE_STRICT`, past its argument checks: `EINVAL` for a
    /// task already in filter mode (`seccomp_may_assign_mode`), else refused
    /// by name.
    async fn guest_seccomp_set_mode_strict<G: Guest<Self>>(
        &self,
        guest: &mut G,
    ) -> Result<i64, Error> {
        let dettid = guest.thread_state().dettid;
        let has_filters = guest.thread_state().guest_seccomp.filters(dettid).is_some();
        if self.guest_seccomp_mode(has_filters) == Some(SECCOMP_MODE_FILTER) {
            return Err(Errno::EINVAL.into());
        }
        self.refuse_guest_seccomp(
            guest,
            Sysno::seccomp,
            Errno::EINVAL,
            "SECCOMP_SET_MODE_STRICT: Detcore does not model strict mode (it would have to end one \
             thread with SIGKILL at a disallowed call and fault its RDTSC)",
        )
        .await
    }

    /// `SECCOMP_SET_MODE_FILTER` with `flags` and the `struct sock_fprog`
    /// at `args`, past `seccomp_precheck`: the program copied and checked as
    /// `seccomp_prepare_user_filter` and `seccomp_prepare_filter`
    /// (seccomp.c:661) do, in their order, then attached to the caller's
    /// filters in Detcore's record (`GuestSeccomp::install`).
    async fn guest_seccomp_set_mode_filter<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        flags: u32,
        args: Option<u64>,
    ) -> Result<i64, Error> {
        let dettid = guest.thread_state().dettid;
        let record = Arc::clone(&guest.thread_state().guest_seccomp);
        // struct sock_fprog { unsigned short len; struct sock_filter *filter; }
        let mut fprog = [0_u8; 16];
        read_guest(&guest.memory(), args.ok_or(Errno::EFAULT)?, &mut fprog)?;
        let len = usize::from(u16::from_ne_bytes([fprog[0], fprog[1]]));
        let filter = u64::from_ne_bytes(fprog[8..16].try_into().expect("8 bytes"));
        if len == 0 || len > BPF_MAXINSNS {
            return Err(Errno::EINVAL.into());
        }
        // no_new_privs, or CAP_SYS_ADMIN in the caller's user namespace
        // (`ns_capable_noaudit(current_user_ns())` reads its effective set).
        if !record.no_new_privs(dettid) {
            match Self::inject_effective_capabilities(guest).await? {
                Some(effective) if effective & (1 << CAP_SYS_ADMIN) != 0 => {}
                Some(_) => return Err(Errno::EACCES.into()),
                None => {
                    return self
                        .refuse_guest_seccomp(
                            guest,
                            sysno,
                            Errno::EACCES,
                            "Detcore cannot read the caller's capabilities to make Linux's \
                             no_new_privs-or-CAP_SYS_ADMIN check for a seccomp filter",
                        )
                        .await;
                }
            }
        }
        // bpf_check_basics_ok, then the copy of the instructions.
        if filter == 0 {
            return Err(Errno::EINVAL.into());
        }
        let mut bytes = vec![0_u8; len * Instruction::SIZE];
        read_guest(&guest.memory(), filter, &mut bytes)?;
        let program = Program::new(
            bytes
                .chunks_exact(Instruction::SIZE)
                .map(|chunk| Instruction::from_bytes(chunk.try_into().expect("chunked")))
                .collect(),
        )?;
        // What Hermit cannot give a filter, refused by name only after every
        // check Linux makes of the arguments, so a probe gets Linux's answer.
        if let Some(reason) = self.guest_seccomp_refusal(&record) {
            return self
                .refuse_guest_seccomp(guest, sysno, Errno::EOPNOTSUPP, reason)
                .await;
        }
        if flags & SECCOMP_FILTER_FLAG_NEW_LISTENER != 0 {
            return self
                .refuse_guest_seccomp(
                    guest,
                    sysno,
                    Errno::EOPNOTSUPP,
                    "SECCOMP_FILTER_FLAG_NEW_LISTENER: Detcore does not model seccomp \
                     user-notification listeners",
                )
                .await;
        }
        // No backend stops an rt_sigreturn at its entry, so it must be
        // allowed whatever its arguments.
        let sigreturn = program
            .verdict_independent_of_arguments(libc::SYS_rt_sigreturn as i32, AUDIT_ARCH_NATIVE);
        if !sigreturn.is_some_and(|ret| Verdict::of(ret).allows()) {
            return self
                .refuse_guest_seccomp(
                    guest,
                    sysno,
                    Errno::EOPNOTSUPP,
                    "the filter does not allow rt_sigreturn whatever its arguments, and Detcore \
                     cannot stop an rt_sigreturn at its entry",
                )
                .await;
        }
        let process = guest.thread_state().detpid.unwrap_or(dettid);
        let live_tasks = Arc::clone(&guest.thread_state().live_tasks);
        let result = {
            let live = live_tasks.lock().expect("live tasks mutex poisoned");
            record.install(dettid, process, program, flags, |tid| !live.has_exited(tid))
        };
        match result {
            Ok(()) => {
                detlog!(
                    "[detcore, dtid {}] seccomp: installed a guest filter (flags {:#x}), {} now",
                    dettid,
                    flags,
                    record.filters(dettid).map_or(0, |filters| filters.count())
                );
                Ok(0)
            }
            Err(InstallError::Errno(errno)) => Err(errno.into()),
            // task_pid_vnr: the thread's ID in the caller's PID namespace,
            // which its own gettid returns there; a thread the namespace
            // cannot see is ESRCH, as `seccomp_can_sync_threads` falls back
            // when that ID is 0.
            Err(InstallError::Unsynchronizable(tid)) => {
                match crate::tool_global::local_pid(guest, tid).await {
                    Ok(Some(pid)) => Ok(i64::from(pid)),
                    Ok(None) => Err(Errno::ESRCH.into()),
                    Err(reason) => {
                        self.refuse_guest_seccomp(
                            guest,
                            sysno,
                            Errno::ESRCH,
                            &format!(
                                "a failed SECCOMP_FILTER_FLAG_TSYNC names thread {tid}, whose ID \
                                 in the caller's PID namespace Detcore cannot tell: {reason}"
                            ),
                        )
                        .await
                    }
                }
            }
        }
    }

    /// At a guest syscall's entry, in its turn: the calling task's filters'
    /// verdict on the call `nr(args)` (`sysno` names it in a refusal),
    /// enforced as `__seccomp_filter` (seccomp.c:1216) enforces it. `None`
    /// lets the call go on to be handled; `Some` is the result of a call the
    /// filters did not allow, which never runs.
    pub(crate) async fn guest_seccomp_entry<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        nr: i32,
        args: [u64; 6],
        check: EntryCheck,
    ) -> Option<Result<i64, Error>> {
        let filters = match check {
            EntryCheck::Run(filters) => filters,
            EntryCheck::Lost => {
                return Some(
                    self.refuse_guest_seccomp(
                        guest,
                        sysno,
                        Errno::ENOSYS,
                        "this task's thread state was read back from a serialized form, which \
                         holds no seccomp filters, and the task had some",
                    )
                    .await,
                );
            }
        };
        // KSTK_EIP: where the task resumes, just past its syscall instruction.
        let instruction_pointer = if filters.reads_instruction_pointer() {
            crate::arch::instruction_pointer(&guest.regs().await)
        } else {
            0
        };
        let data = SeccompData {
            nr,
            arch: AUDIT_ARCH_NATIVE,
            instruction_pointer,
            args,
        };
        let ret = run_filters(&filters, &data);
        let verdict = Verdict::of(ret);
        if verdict.allows() {
            return None;
        }
        let dettid = guest.thread_state().dettid;
        detlog!(
            "[detcore, dtid {}] seccomp: the guest's filters return {:#x} ({:?}) for syscall {} ({})",
            dettid,
            ret,
            verdict,
            nr,
            sysno
        );
        let refusal = match verdict {
            Verdict::Allow | Verdict::Log => return None,
            Verdict::Errno(0) => return Some(Ok(0)),
            Verdict::Errno(errno) => {
                return Some(Err(Errno::new(errno as i32).into()));
            }
            // No tracer can be attached: Detcore refuses ptrace to every
            // guest.
            Verdict::Trace(_) => return Some(Err(Errno::ENOSYS.into())),
            // No listener can exist: SECCOMP_FILTER_FLAG_NEW_LISTENER is
            // refused.
            Verdict::UserNotif => return Some(Err(Errno::ENOSYS.into())),
            Verdict::Trap(data) => format!(
                "a guest seccomp filter returned SECCOMP_RET_TRAP (data {data}) for syscall {nr}; \
                 Detcore does not yet raise seccomp's SIGSYS"
            ),
            Verdict::KillThread => format!(
                "a guest seccomp filter returned SECCOMP_RET_KILL_THREAD for syscall {nr}; \
                 Detcore does not yet end a task with seccomp's SIGSYS"
            ),
            Verdict::KillProcess => format!(
                "a guest seccomp filter returned SECCOMP_RET_KILL_PROCESS ({ret:#x}) for syscall \
                 {nr}; Detcore does not yet end a process with seccomp's SIGSYS"
            ),
        };
        Some(
            self.refuse_guest_seccomp(guest, sysno, Errno::ENOSYS, &refusal)
                .await,
        )
    }
}

/// What a task's `status` shows of its seccomp state
/// (`Detcore::guest_seccomp_status`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StatusView {
    pub(crate) no_new_privs: bool,
    /// `Seccomp`, where known.
    pub(crate) mode: Option<u32>,
    /// `Seccomp_filters`, where known.
    pub(crate) filters: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const NR_GETPID: u32 = 39;
    const NR_WRITE: u32 = 1;

    fn data(nr: u32, args: [u64; 6]) -> SeccompData {
        SeccompData {
            nr: nr as i32,
            arch: AUDIT_ARCH_NATIVE,
            instruction_pointer: 0x4000_1234,
            args,
        }
    }

    /// The usual shape: check the architecture, then return `on_nr` for
    /// syscall `nr` and allow every other.
    fn deny(nr: u32, on_nr: u32) -> Program {
        Program::new(vec![
            Instruction::stmt(LD_W_ABS, 4),
            Instruction::jump(JMP_JEQ_K, AUDIT_ARCH_NATIVE, 1, 0),
            Instruction::stmt(RET_K, SECCOMP_RET_KILL_PROCESS),
            Instruction::stmt(LD_W_ABS, 0),
            Instruction::jump(JMP_JEQ_K, nr, 0, 1),
            Instruction::stmt(RET_K, on_nr),
            Instruction::stmt(RET_K, SECCOMP_RET_ALLOW),
        ])
        .unwrap()
    }

    fn chain(programs: Vec<Program>) -> Arc<Filter> {
        let record = GuestSeccomp::of_first_task(DetTid::from_raw(1), DetPid::from_raw(1));
        for program in programs {
            record
                .install(DetTid::from_raw(1), DetPid::from_raw(1), program, 0, |_| {
                    true
                })
                .unwrap();
        }
        record.filters(DetTid::from_raw(1)).unwrap()
    }

    #[test]
    fn a_filter_returns_its_verdict_for_the_syscall_it_names() {
        let program = deny(NR_GETPID, SECCOMP_RET_ERRNO | libc::EPERM as u32);
        assert_eq!(program.run(&data(NR_GETPID, [0; 6])), SECCOMP_RET_ERRNO | 1);
        assert_eq!(program.run(&data(NR_WRITE, [0; 6])), SECCOMP_RET_ALLOW);
        // Another architecture is killed.
        let mut foreign = data(NR_WRITE, [0; 6]);
        foreign.arch = 0x4000_0003;
        assert_eq!(program.run(&foreign), SECCOMP_RET_KILL_PROCESS);
    }

    #[test]
    fn argument_words_are_read_in_native_byte_order() {
        // Return the low half of args[2] plus the high half of args[5].
        let program = Program::new(vec![
            Instruction::stmt(LD_W_ABS, 16 + 2 * 8),
            Instruction::stmt(MISC_TAX, 0),
            Instruction::stmt(LD_W_ABS, 20 + 5 * 8),
            Instruction::stmt(ALU_ADD_X, 0),
            Instruction::stmt(RET_A, 0),
        ])
        .unwrap();
        let mut args = [0_u64; 6];
        args[2] = 0xdead_0000_0000_0007;
        args[5] = 0x0000_0030_ffff_ffff;
        assert_eq!(program.run(&data(0, args)), 7 + 0x30);
        // The instruction pointer's halves.
        let ip = Program::new(vec![
            Instruction::stmt(LD_W_ABS, 12),
            Instruction::stmt(ST, 3),
            Instruction::stmt(LD_W_ABS, 8),
            Instruction::stmt(LDX_MEM, 3),
            Instruction::stmt(ALU_XOR_X, 0),
            Instruction::stmt(RET_A, 0),
        ])
        .unwrap();
        assert!(ip.reads_instruction_pointer());
        let mut at = data(0, [0; 6]);
        at.instruction_pointer = 0x0000_0001_0000_00ff;
        assert_eq!(ip.run(&at), 0xff ^ 1);
    }

    #[test]
    fn alu_semantics_follow_the_classic_conversion() {
        let run = |insns: Vec<Instruction>| Program::new(insns).unwrap().run(&data(0, [0; 6]));
        // A division by a zero X returns 0 from the program.
        assert_eq!(
            run(vec![
                Instruction::stmt(LD_IMM, 10),
                Instruction::stmt(LDX_IMM, 0),
                Instruction::stmt(ALU_DIV_X, 0),
                Instruction::stmt(RET_K, SECCOMP_RET_ALLOW),
            ]),
            0
        );
        // A shift by X uses its low five bits.
        assert_eq!(
            run(vec![
                Instruction::stmt(LD_IMM, 1),
                Instruction::stmt(LDX_IMM, 33),
                Instruction::stmt(ALU_LSH_X, 0),
                Instruction::stmt(RET_A, 0),
            ]),
            2
        );
        // Wrapping arithmetic, negation, length loads.
        assert_eq!(
            run(vec![
                Instruction::stmt(LD_IMM, 0),
                Instruction::stmt(ALU_SUB_K, 1),
                Instruction::stmt(ALU_NEG, 0),
                Instruction::stmt(LDX_W_LEN, 0),
                Instruction::stmt(ALU_MUL_X, 0),
                Instruction::stmt(RET_A, 0),
            ]),
            64
        );
        // JSET and JGE against X.
        assert_eq!(
            run(vec![
                Instruction::stmt(LD_IMM, 6),
                Instruction::jump(JMP_JSET_K, 4, 0, 2),
                Instruction::stmt(LDX_IMM, 6),
                Instruction::jump(JMP_JGE_X, 0, 1, 0),
                Instruction::stmt(RET_K, 1),
                Instruction::stmt(RET_K, 2),
            ]),
            2
        );
    }

    #[test]
    fn validation_rejects_what_linux_rejects() {
        let ret = Instruction::stmt(RET_K, SECCOMP_RET_ALLOW);
        let invalid = |insns: Vec<Instruction>| Program::new(insns).unwrap_err();
        assert_eq!(invalid(vec![]), Errno::EINVAL);
        assert_eq!(invalid(vec![ret; BPF_MAXINSNS + 1]), Errno::EINVAL);
        assert!(Program::new(vec![ret; BPF_MAXINSNS]).is_ok());
        // No return at the end.
        assert_eq!(invalid(vec![Instruction::stmt(LD_IMM, 0)]), Errno::EINVAL);
        // Unaligned, out-of-range, byte and half-word loads; indirect loads.
        for k in [1, 2, 64, 0xffff_f000] {
            assert_eq!(
                invalid(vec![Instruction::stmt(LD_W_ABS, k), ret]),
                Errno::EINVAL
            );
        }
        for code in [
            LD_H_ABS, LD_B_ABS, LD_W_IND, LDX_B_MSH, ALU_MOD_K, ALU_MOD_X,
        ] {
            assert_eq!(
                invalid(vec![Instruction::stmt(code, 4), ret]),
                Errno::EINVAL
            );
        }
        // A constant division by zero, an oversized shift, a scratch word
        // out of range, a jump out of the program.
        assert_eq!(
            invalid(vec![Instruction::stmt(ALU_DIV_K, 0), ret]),
            Errno::EINVAL
        );
        assert_eq!(
            invalid(vec![Instruction::stmt(ALU_LSH_K, 32), ret]),
            Errno::EINVAL
        );
        assert_eq!(invalid(vec![Instruction::stmt(ST, 16), ret]), Errno::EINVAL);
        assert_eq!(
            invalid(vec![Instruction::stmt(JMP_JA, 1), ret]),
            Errno::EINVAL
        );
        assert_eq!(
            invalid(vec![Instruction::jump(JMP_JEQ_K, 0, 1, 0), ret]),
            Errno::EINVAL
        );
        // An unknown opcode.
        assert_eq!(
            invalid(vec![Instruction::stmt(0x0e, 0), ret]),
            Errno::EINVAL
        );
        // A read of a scratch word no path wrote, and one only one branch
        // wrote.
        assert_eq!(
            invalid(vec![Instruction::stmt(LD_MEM, 0), ret]),
            Errno::EINVAL
        );
        assert_eq!(
            invalid(vec![
                Instruction::jump(JMP_JEQ_K, 0, 0, 1),
                Instruction::stmt(ST, 0),
                Instruction::stmt(LD_MEM, 0),
                ret,
            ]),
            Errno::EINVAL
        );
        // Written on both branches: valid.
        assert!(
            Program::new(vec![
                Instruction::stmt(ST, 0),
                Instruction::jump(JMP_JEQ_K, 0, 0, 1),
                Instruction::stmt(ST, 1),
                Instruction::stmt(LD_MEM, 0),
                ret,
            ])
            .is_ok()
        );
    }

    #[test]
    fn the_lowest_action_wins_and_the_newest_wins_a_tie() {
        let errno = |n: u32| SECCOMP_RET_ERRNO | n;
        // Installed in order: ERRNO(5), ERRNO(7). The newest runs first, so
        // its datum wins the tie.
        let filters = chain(vec![deny(NR_GETPID, errno(5)), deny(NR_GETPID, errno(7))]);
        assert_eq!(run_filters(&filters, &data(NR_GETPID, [0; 6])), errno(7));
        assert_eq!(filters.count(), 2);
        // A stricter action beats ERRNO whichever filter returns it, and
        // KILL_PROCESS (negative when signed) beats KILL_THREAD (0).
        let filters = chain(vec![
            deny(NR_GETPID, SECCOMP_RET_TRAP | 3),
            deny(NR_GETPID, errno(7)),
            deny(NR_GETPID, SECCOMP_RET_LOG),
        ]);
        assert_eq!(
            run_filters(&filters, &data(NR_GETPID, [0; 6])),
            SECCOMP_RET_TRAP | 3
        );
        let filters = chain(vec![
            deny(NR_GETPID, SECCOMP_RET_KILL_THREAD),
            deny(NR_GETPID, SECCOMP_RET_KILL_PROCESS),
        ]);
        assert_eq!(
            run_filters(&filters, &data(NR_GETPID, [0; 6])),
            SECCOMP_RET_KILL_PROCESS
        );
        // Every filter allows another call.
        assert_eq!(
            run_filters(&filters, &data(NR_WRITE, [0; 6])),
            SECCOMP_RET_ALLOW
        );
    }

    #[test]
    fn verdicts_follow_seccomp_filter() {
        assert_eq!(Verdict::of(SECCOMP_RET_ALLOW | 9), Verdict::Allow);
        assert_eq!(Verdict::of(SECCOMP_RET_LOG), Verdict::Log);
        assert_eq!(Verdict::of(SECCOMP_RET_ERRNO | 1), Verdict::Errno(1));
        assert_eq!(Verdict::of(SECCOMP_RET_ERRNO), Verdict::Errno(0));
        assert_eq!(
            Verdict::of(SECCOMP_RET_ERRNO | 0xffff),
            Verdict::Errno(MAX_ERRNO)
        );
        assert_eq!(Verdict::of(SECCOMP_RET_TRAP | 2), Verdict::Trap(2));
        assert_eq!(Verdict::of(SECCOMP_RET_TRACE | 2), Verdict::Trace(2));
        assert_eq!(Verdict::of(SECCOMP_RET_USER_NOTIF), Verdict::UserNotif);
        assert_eq!(
            Verdict::of(SECCOMP_RET_KILL_THREAD | 4),
            Verdict::KillThread
        );
        assert_eq!(Verdict::of(SECCOMP_RET_KILL_PROCESS), Verdict::KillProcess);
        // An action Linux does not know kills the process.
        assert_eq!(Verdict::of(0x0001_0000), Verdict::KillProcess);
        assert_eq!(Verdict::of(0x7ff8_0000), Verdict::KillProcess);
    }

    #[test]
    fn an_argument_independent_verdict_is_found_or_refused() {
        let program = deny(NR_GETPID, SECCOMP_RET_ERRNO | 1);
        assert_eq!(
            program.verdict_independent_of_arguments(15, AUDIT_ARCH_NATIVE),
            Some(SECCOMP_RET_ALLOW)
        );
        assert_eq!(
            program.verdict_independent_of_arguments(NR_GETPID as i32, AUDIT_ARCH_NATIVE),
            Some(SECCOMP_RET_ERRNO | 1)
        );
        // A program that looks at an argument first cannot be decided.
        let by_argument = Program::new(vec![
            Instruction::stmt(LD_W_ABS, 16),
            Instruction::jump(JMP_JEQ_K, 0, 0, 1),
            Instruction::stmt(RET_K, SECCOMP_RET_ALLOW),
            Instruction::stmt(RET_K, SECCOMP_RET_KILL_PROCESS),
        ])
        .unwrap();
        assert_eq!(
            by_argument.verdict_independent_of_arguments(15, AUDIT_ARCH_NATIVE),
            None
        );
    }

    #[test]
    fn a_child_inherits_and_an_exec_keeps_the_filters() {
        let (leader, thread, child) = (
            DetTid::from_raw(10),
            DetTid::from_raw(11),
            DetTid::from_raw(12),
        );
        let record = GuestSeccomp::of_first_task(leader, leader);
        record.set_no_new_privs(leader, leader);
        record
            .install(
                leader,
                leader,
                deny(NR_GETPID, SECCOMP_RET_ERRNO | 1),
                0,
                |_| true,
            )
            .unwrap();
        record.inherit(leader, thread, leader);
        record.inherit(leader, child, child);
        assert_eq!(record.status(thread), Some((true, 1)));
        assert_eq!(record.status(child), Some((true, 1)));
        assert!(Arc::ptr_eq(
            &record.filters(child).unwrap(),
            &record.filters(leader).unwrap()
        ));
        // A nonleader exec by `thread`: it becomes `leader`, the old leader
        // is gone, and the child's process is untouched.
        record
            .install(
                thread,
                leader,
                deny(NR_WRITE, SECCOMP_RET_ERRNO | 2),
                0,
                |_| true,
            )
            .unwrap();
        record.at_exec(thread, leader);
        assert_eq!(record.status(leader), Some((true, 2)));
        assert_eq!(record.status(thread), None);
        assert_eq!(record.status(child), Some((true, 1)));
    }

    #[test]
    fn tsync_synchronizes_live_siblings_or_names_the_first_it_cannot() {
        let (leader, a, b) = (
            DetTid::from_raw(20),
            DetTid::from_raw(21),
            DetTid::from_raw(22),
        );
        let record = GuestSeccomp::of_first_task(leader, leader);
        record.inherit(leader, a, leader);
        record.inherit(leader, b, leader);
        record.set_no_new_privs(leader, leader);
        // TSYNC from the leader reaches both threads, with no_new_privs.
        record
            .install(
                leader,
                leader,
                deny(NR_GETPID, SECCOMP_RET_ERRNO | 1),
                SECCOMP_FILTER_FLAG_TSYNC,
                |_| true,
            )
            .unwrap();
        assert_eq!(record.status(a), Some((true, 1)));
        assert_eq!(record.status(b), Some((true, 1)));
        // Thread a adds a filter of its own: the leader's chain is now an
        // ancestor of a's, but a's is not of the leader's, so a TSYNC from
        // the leader fails naming a, or ESRCH with TSYNC_ESRCH.
        record
            .install(a, leader, deny(NR_WRITE, SECCOMP_RET_ERRNO | 2), 0, |_| {
                true
            })
            .unwrap();
        let tsync = |flags| {
            record.install(
                leader,
                leader,
                deny(NR_WRITE, SECCOMP_RET_ERRNO | 3),
                flags,
                |_| true,
            )
        };
        assert_eq!(
            tsync(SECCOMP_FILTER_FLAG_TSYNC),
            Err(InstallError::Unsynchronizable(a))
        );
        assert_eq!(
            tsync(SECCOMP_FILTER_FLAG_TSYNC | SECCOMP_FILTER_FLAG_TSYNC_ESRCH),
            Err(InstallError::Errno(Errno::ESRCH))
        );
        assert_eq!(record.status(leader), Some((true, 1)));
        // A thread that is not live (an exited one) is skipped.
        record
            .install(
                leader,
                leader,
                deny(NR_WRITE, SECCOMP_RET_ERRNO | 3),
                SECCOMP_FILTER_FLAG_TSYNC,
                |tid| tid != a,
            )
            .unwrap();
        assert_eq!(record.status(b), Some((true, 2)));
        assert_eq!(record.status(a), Some((true, 2)));
        // b now has the leader's chain, a its own.
        assert!(Arc::ptr_eq(
            &record.filters(b).unwrap(),
            &record.filters(leader).unwrap()
        ));
        assert!(!Arc::ptr_eq(
            &record.filters(a).unwrap(),
            &record.filters(leader).unwrap()
        ));
    }

    #[test]
    fn the_chain_length_limit_is_enomem() {
        let record = GuestSeccomp::of_first_task(DetTid::from_raw(1), DetTid::from_raw(1));
        let big = || {
            Program::new(vec![
                Instruction::stmt(RET_K, SECCOMP_RET_ALLOW);
                BPF_MAXINSNS
            ])
            .unwrap()
        };
        // Seven fit: (4096 + 4) * 6 + 4096 = 28696; an eighth would need
        // (4096 + 4) * 7 + 4096 = 32796 > 32768.
        for _ in 0..7 {
            record
                .install(DetTid::from_raw(1), DetTid::from_raw(1), big(), 0, |_| true)
                .unwrap();
        }
        assert_eq!(
            record.install(DetTid::from_raw(1), DetTid::from_raw(1), big(), 0, |_| true),
            Err(InstallError::Errno(Errno::ENOMEM))
        );
    }

    #[test]
    fn the_entry_check_costs_one_load_until_a_filter_exists() {
        let tid = DetTid::from_raw(5);
        let record = GuestSeccomp::of_first_task(tid, tid);
        let mut cache = FilterCache::default();
        assert!(record.entry_check(tid, &mut cache).is_none());
        record
            .install(tid, tid, deny(NR_GETPID, SECCOMP_RET_ERRNO | 1), 0, |_| {
                true
            })
            .unwrap();
        assert!(matches!(
            record.entry_check(tid, &mut cache),
            Some(EntryCheck::Run(_))
        ));
        // Another task of the run without filters runs none.
        let other = DetTid::from_raw(6);
        record.inherit(DetTid::from_raw(99), other, other);
        assert!(
            record
                .entry_check(other, &mut FilterCache::default())
                .is_none()
        );
        // A record read back from a form that held filters refuses.
        assert!(matches!(
            GuestSeccomp::read_back(true).entry_check(tid, &mut cache),
            Some(EntryCheck::Lost)
        ));
    }

    #[test]
    fn seccomp_prechecks_follow_do_seccomp() {
        // libseccomp's flag probes: a supported flag with NULL arguments
        // faults, an unknown one is EINVAL.
        for flag in [
            0,
            SECCOMP_FILTER_FLAG_TSYNC,
            SECCOMP_FILTER_FLAG_LOG,
            SECCOMP_FILTER_FLAG_SPEC_ALLOW,
            SECCOMP_FILTER_FLAG_NEW_LISTENER,
            SECCOMP_FILTER_FLAG_TSYNC_ESRCH,
        ] {
            assert_eq!(
                seccomp_precheck(SECCOMP_SET_MODE_FILTER, flag, false),
                Err(Errno::EFAULT),
                "{flag:#x}"
            );
        }
        assert_eq!(
            seccomp_precheck(SECCOMP_SET_MODE_FILTER, 1 << 6, false),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            seccomp_precheck(
                SECCOMP_SET_MODE_FILTER,
                SECCOMP_FILTER_FLAG_TSYNC | SECCOMP_FILTER_FLAG_NEW_LISTENER,
                true
            ),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            seccomp_precheck(
                SECCOMP_SET_MODE_FILTER,
                SECCOMP_FILTER_FLAG_TSYNC
                    | SECCOMP_FILTER_FLAG_NEW_LISTENER
                    | SECCOMP_FILTER_FLAG_TSYNC_ESRCH,
                true
            ),
            Ok(())
        );
        assert_eq!(
            seccomp_precheck(
                SECCOMP_SET_MODE_FILTER,
                SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV,
                true
            ),
            Err(Errno::EINVAL)
        );
        // libseccomp's seccomp(2) probe: strict mode with flags is EINVAL.
        assert_eq!(
            seccomp_precheck(SECCOMP_SET_MODE_STRICT, 1, false),
            Err(Errno::EINVAL)
        );
        assert_eq!(seccomp_precheck(SECCOMP_SET_MODE_STRICT, 0, false), Ok(()));
        assert_eq!(
            seccomp_precheck(SECCOMP_GET_ACTION_AVAIL, 1, true),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            seccomp_precheck(SECCOMP_GET_NOTIF_SIZES, 0, false),
            Err(Errno::EFAULT)
        );
        assert_eq!(seccomp_precheck(4, 0, true), Err(Errno::EINVAL));
    }

    /// The sizes `SECCOMP_GET_NOTIF_SIZES` reports are the UAPI structures'.
    #[test]
    fn notification_sizes_are_the_uapi_structures() {
        assert_eq!(
            usize::from(SECCOMP_NOTIF_SIZE),
            std::mem::size_of::<libc::seccomp_notif>()
        );
        assert_eq!(
            usize::from(SECCOMP_NOTIF_RESP_SIZE),
            std::mem::size_of::<libc::seccomp_notif_resp>()
        );
        assert_eq!(
            SECCOMP_DATA_SIZE as usize,
            std::mem::size_of::<libc::seccomp_data>()
        );
    }

    #[test]
    fn available_actions_are_the_modelled_ones() {
        for action in [
            SECCOMP_RET_ERRNO,
            SECCOMP_RET_TRACE,
            SECCOMP_RET_LOG,
            SECCOMP_RET_ALLOW,
        ] {
            assert!(action_available(action), "{action:#x}");
        }
        for action in [
            SECCOMP_RET_KILL_PROCESS,
            SECCOMP_RET_KILL_THREAD,
            SECCOMP_RET_TRAP,
            SECCOMP_RET_USER_NOTIF,
            1,
            SECCOMP_RET_ERRNO | 1,
        ] {
            assert!(!action_available(action), "{action:#x}");
        }
    }
}
