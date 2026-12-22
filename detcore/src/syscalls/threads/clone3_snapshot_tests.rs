/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! What Detcore records about a guest `clone3` is what the backend runs, and
//! no `clone3` is issued from the guest's own struct.
//!
//! Without sequentialized threads a sibling thread can rewrite the guest's
//! `struct clone_args`, and the `set_tid` array it names, while Detcore
//! handles the call. Linux reads the struct once, and the array right after it
//! (`copy_clone_args_from_user`, kernel/fork.c), and acts only on those
//! copies. These tests play the sibling, whose stores land after Detcore has
//! read the struct and its array and before the backend runs the injected
//! call, and check that what Detcore records and checks for the child is what
//! the backend runs: the flags in `ThreadState::clone_flags`, which the
//! child's initialization consumes, and the `set_tid` entry that the
//! reused-id refusal asks the global state about.
//!
//! A call whose copies cannot be staged is not issued from the guest's own
//! struct or array instead: the backend would read them a second time, which
//! is the race the copies close. Where the one read decides Linux's answer
//! (E2BIG, EINVAL, EFAULT) the call gets that answer, and where only Detcore's
//! staging fails it is refused by name. In every such case nothing reaches the
//! backend, which these tests assert along with the answer.
//!
//! That holds for every plan (`ClonePlan`): the call a plan makes, the guest's
//! own call that a chosen-ID plan falls back to, and the call made as made for
//! a host ID are issued from the copies too. The guest's bytes under the
//! copies are put back, and the kernel's stores through the struct's pointers
//! survive that. A pointer that leads to the copies through a second mapping of
//! the same shared memory is refused like one that leads into them. Copies on
//! the stack are staged only where threads are sequentialized, so the caller
//! holds its turn throughout and the copies are not read back, but for a
//! vfork, whose parent gives its turn up: they are read back as a check on the
//! scheduler's barrier, and a call whose copies changed is refused by name, or,
//! if it created a task, ends the run by policy. Where threads are not
//! sequentialized no call is issued from the stack: it is answered ENOSYS and
//! named, which the tests that put a store back inside the call show (they
//! fail if a call is issued there).
//!
//! A run whose backend has the reserved-input page (`Scenario::with_page`)
//! issues a call planned for a chosen ID from that page, memory the guest can
//! neither write nor unmap, and touches no byte of the guest's stack for it.
//! The last tests of the module check that routing, and which calls stay on
//! the stack beside a page.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use futures::FutureExt;
use reverie::GlobalTool;
use reverie::Tid;
use reverie::Tool;
use reverie::reserved_input::InputAbi;
use reverie::reserved_input::InputExposure;
use reverie::reserved_input::InputGrantKind;
use reverie::reserved_input::InputInjectionError;
use reverie::reserved_input::InputOperationScope;
use reverie::reserved_input::InputTarget;
use reverie::reserved_input::InputTaskId;
use reverie::reserved_input::PhysicalInjectionReceipt;
use reverie::reserved_input::ReservedInputControl;
use reverie::reserved_input::ReservedInputImage;
use reverie::reserved_input::ReservedInputLayout;
use reverie::syscalls::LocalMemory;
use reverie::syscalls::family::CloneFamily;

use super::*;
use crate::config::Config;
use crate::syscalls::chosen_ids::ChosenId;
use crate::syscalls::chosen_ids::Clone3Read;
use crate::syscalls::chosen_ids::ClonePlan;
use crate::syscalls::chosen_ids::FaultWitness;
use crate::syscalls::chosen_ids::read_clone_args;
use crate::syscalls::chosen_ids::read_clone3_set_tid;
use crate::tool_global::GlobalRequest;
use crate::tool_global::GlobalResponse;
use crate::tool_global::GlobalState;

/// What a run that ends by policy reports, where the double stops it: before
/// the end of the process, which a test cannot see.
#[derive(Debug)]
struct PolicyRefused(String);

const ARGS_SIZE: usize = CLONE_ARGS_SIZE_VER2;
/// The offsets of `set_tid` and `set_tid_size` in `struct clone_args`.
const SET_TID: usize = 64;
const SET_TID_SIZE: usize = 72;
/// The offsets of the three addresses the kernel writes through.
const PIDFD: usize = 8;
const CHILD_TID: usize = 16;
const PARENT_TID: usize = 24;
const STACK: usize = 40;
const STACK_SIZE: usize = 48;
/// The most entries a `set_tid` array can have (`MAX_PID_NS_LEVEL`).
const MAX_ENTRIES: usize = 32;
const NEWPID: u64 = libc::CLONE_NEWPID as u64;
const UNTRACED: u64 = libc::CLONE_UNTRACED as u64;
const SIGCHLD: u64 = libc::SIGCHLD as u64;
/// The flags that make the kernel use a pointer of the struct: `pidfd` is
/// written for `CLONE_PIDFD`, `child_tid` is kept for `CLONE_CHILD_SETTID`
/// (the child stores its ID there) and for `CLONE_CHILD_CLEARTID` (cleared
/// when the child exits), `parent_tid` is written for `CLONE_PARENT_SETTID`.
/// Without its flag a pointer is never read or written
/// (`copy_process` and `kernel_clone`, kernel/fork.c).
const PIDFD_FLAG: u64 = libc::CLONE_PIDFD as u64;
const CHILD_SETTID: u64 = libc::CLONE_CHILD_SETTID as u64;
const CHILD_CLEARTID: u64 = libc::CLONE_CHILD_CLEARTID as u64;
const PARENT_SETTID: u64 = libc::CLONE_PARENT_SETTID as u64;
/// The size of a page, of which the memory these tests map is made.
const PAGE: usize = 4096;
/// A backend's stack scratch starts its allocations 128 bytes below the stack
/// pointer.
const RED_ZONE: usize = 128;
/// What the copies take in the scratch: the struct's, and the array's.
const STRUCT_COPY: usize = CLONE3_STAGED_MAX;
const ARRAY_COPY: usize = CLONE3_STAGED_SET_TID;
/// What Detcore says a refusal is for its staging, which these tests find in
/// the reason the refusal names.
const NOT_READABLE: &str = "the stack below it cannot be read";
const NOT_WRITABLE: &str = "the stack below it cannot be written";
const POINTER_INTO_COPIES: &str = "one of its pointers leads into the staged copies";
const STACK_TOO_LOW: &str = "the stack pointer is too low to stage them";
const SECOND_MAPPING: &str = "through a second mapping of the same shared memory";

/// A `struct clone_args` of the largest size Linux 6.17 reads, with these
/// fields and the rest zero.
fn clone_args(flags: u64, exit_signal: u64, child_tid: u64) -> [u8; ARGS_SIZE] {
    let mut bytes = [0_u8; ARGS_SIZE];
    bytes[0..8].copy_from_slice(&flags.to_ne_bytes());
    bytes[16..24].copy_from_slice(&child_tid.to_ne_bytes());
    bytes[32..40].copy_from_slice(&exit_signal.to_ne_bytes());
    bytes
}

/// `args` with the word at `offset` set to `value`.
fn with_word(mut args: [u8; ARGS_SIZE], offset: usize, value: u64) -> [u8; ARGS_SIZE] {
    args[offset..offset + 8].copy_from_slice(&value.to_ne_bytes());
    args
}

/// `args` with the pointer at `field` (`PIDFD`, `CHILD_TID` or `PARENT_TID`)
/// set to `pointer`, and the flag that makes the kernel use it set too
/// (`PIDFD_FLAG`, `CHILD_SETTID` or `PARENT_SETTID`).
fn with_pointer(args: [u8; ARGS_SIZE], field: usize, pointer: u64) -> [u8; ARGS_SIZE] {
    let flag = match field {
        PIDFD => PIDFD_FLAG,
        CHILD_TID => CHILD_SETTID,
        PARENT_TID => PARENT_SETTID,
        _ => panic!("no pointer of the struct is at offset {field}"),
    };
    let flags = word_at(&args, 0) | flag;
    with_word(with_word(args, field, pointer), 0, flags)
}

/// A child stack of its own that Linux takes (`clone3_stack_valid`,
/// kernel/fork.c): an address and a size, both set, and a range that
/// `access_ok` allows. An address with no size, or a size with no address, is
/// EINVAL.
const CHILD_STACK: u64 = 0x7000;
const CHILD_STACK_SIZE: u64 = 0x1000;

/// `args` with a child stack of its own at `stack`, `size` bytes long.
fn with_child_stack(args: [u8; ARGS_SIZE], stack: u64, size: u64) -> [u8; ARGS_SIZE] {
    with_word(with_word(args, STACK, stack), STACK_SIZE, size)
}

fn flags_of(bytes: &[u8]) -> u64 {
    u64::from_ne_bytes(bytes[0..8].try_into().unwrap())
}

fn word_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_ne_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

/// The flags Detcore recorded for the call, as bits.
fn recorded(call: &Injected) -> Option<u64> {
    call.recorded_flags.map(|flags| flags.bits())
}

/// The stack pointer of a guest whose stack is the arena `scratch`: its end.
fn arena_rsp(scratch: &[u8; 4096]) -> usize {
    (scratch.as_ptr() as usize + scratch.len()) & !15
}

/// A stack scratch in this process's memory, standing in for a backend's.
struct ArenaStack {
    floor: usize,
    top: usize,
    sp: usize,
    capacity: usize,
    writes: Vec<(usize, Vec<u8>)>,
    commit: Result<(), Errno>,
    /// How many commits to a scratch of this guest have succeeded.
    commits: Arc<AtomicUsize>,
    /// How many have been tried, the failed ones included.
    attempts: Arc<AtomicUsize>,
}

struct ArenaStackGuard;

impl Drop for ArenaStackGuard {
    fn drop(&mut self) {}
}

impl ArenaStack {
    fn allocate(&mut self, bytes: Vec<u8>, align: usize) -> usize {
        let address = (self.sp - bytes.len()) & !(align - 1);
        assert!(address >= self.floor, "the test scratch overflowed");
        self.sp = address;
        self.writes.push((address, bytes));
        address
    }
}

impl Stack for ArenaStack {
    type StackGuard = ArenaStackGuard;

    fn size(&self) -> usize {
        self.top - self.sp
    }
    fn capacity(&self) -> usize {
        self.capacity
    }
    fn push<'stack, T>(&mut self, value: T) -> Addr<'stack, T> {
        assert!(
            self.size() + std::mem::size_of::<T>() <= self.capacity,
            "the backend's scratch overflowed: a clone3 must check its capacity first"
        );
        let bytes = unsafe {
            std::slice::from_raw_parts(
                std::ptr::from_ref(&value).cast::<u8>(),
                std::mem::size_of::<T>(),
            )
        }
        .to_vec();
        let address = self.allocate(bytes, std::mem::align_of::<T>());
        Addr::from_raw(address).expect("the test scratch is not at address zero")
    }
    fn reserve<'stack, T>(&mut self) -> AddrMut<'stack, T> {
        let address = self.allocate(vec![0; std::mem::size_of::<T>()], std::mem::align_of::<T>());
        AddrMut::from_raw(address).expect("the test scratch is not at address zero")
    }
    fn commit(self) -> Result<Self::StackGuard, Errno> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        // A commit that fails has written the copies by then, as a backend's may
        // (its failure comes after its writes), so that what the caller puts
        // back shows.
        let mut memory = LocalMemory::new();
        for (address, bytes) in &self.writes {
            memory.write_exact(AddrMut::<u8>::from_raw(*address).unwrap(), bytes)?;
        }
        self.commit?;
        self.commits.fetch_add(1, Ordering::SeqCst);
        Ok(ArenaStackGuard)
    }
}

/// Two pages of this process's memory with these protections, which stand for
/// the guest's stack where a test needs part of it unreadable. Or two pages of
/// a memfd, mapped twice at once ([`Pages::shared`]).
struct Pages {
    base: usize,
    /// The second mapping of the same two pages, and the memfd they are of.
    twin: Option<(usize, libc::c_int)>,
}

impl Pages {
    fn new(first: libc::c_int, second: libc::c_int) -> Self {
        let mapping = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                2 * PAGE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(mapping, libc::MAP_FAILED);
        let base = mapping as usize;
        for (index, protection) in [first, second].into_iter().enumerate() {
            let page = (base + index * PAGE) as *mut libc::c_void;
            assert_eq!(unsafe { libc::mprotect(page, PAGE, protection) }, 0);
        }
        Self { base, twin: None }
    }

    /// Two pages of a memfd, shared and writable, mapped at `base` and again
    /// at the twin: a store through either mapping is seen through the other,
    /// at the same offset, as for any second mapping of one shared file.
    fn shared() -> Self {
        let fd = unsafe { libc::memfd_create(c"clone3-alias".as_ptr(), 0) };
        assert!(fd >= 0, "memfd_create");
        assert_eq!(unsafe { libc::ftruncate(fd, 2 * PAGE as libc::off_t) }, 0);
        let map = || {
            let mapping = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    2 * PAGE,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                )
            };
            assert_ne!(mapping, libc::MAP_FAILED);
            mapping as usize
        };
        let (base, twin) = (map(), map());
        Self {
            base,
            twin: Some((twin, fd)),
        }
    }

    /// Two pages of a memfd, mapped at `base` privately (a store through it
    /// makes a page of its own, seen through no other mapping) and again, shared,
    /// at the twin: the same file at the same offsets, not the same memory.
    fn private_over_shared() -> Self {
        let pages = Self::shared();
        let (twin, fd) = pages.twin.expect("a shared pair of mappings");
        // Replace the first mapping by a private one of the same file.
        let remapped = unsafe {
            libc::mmap(
                pages.base as *mut libc::c_void,
                2 * PAGE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_FIXED,
                fd,
                0,
            )
        };
        assert_eq!(remapped as usize, pages.base);
        let _ = twin;
        pages
    }

    /// The address of the twin's byte that is the byte at `address` of the
    /// first mapping.
    fn in_twin(&self, address: usize) -> usize {
        let (twin, _) = self.twin.expect("a shared pair of mappings");
        twin + (address - self.base)
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        let _ = unsafe { libc::munmap(self.base as *mut libc::c_void, 2 * PAGE) };
        if let Some((twin, fd)) = self.twin {
            let _ = unsafe { libc::munmap(twin as *mut libc::c_void, 2 * PAGE) };
            let _ = unsafe { libc::close(fd) };
        }
    }
}

/// Where the guest's stack pointer is, and what lies below it.
enum StackAt {
    /// At the end of the arena the scenario owns, which is the stack below it.
    Arena,
    /// At this address, below which a test stages nothing.
    Pointer(usize),
    /// At this address, which has no relation to the memory the backend lends
    /// as its scratch: an arena of its own, the scenario's, from whose end the
    /// copies are staged.
    Lent(usize),
    /// This many bytes above the boundary of two pages, which are the stack
    /// below it.
    Pages(Pages, usize),
}

/// One `clone3` as the backend received it.
struct Injected {
    /// Where the call's `struct clone_args` was, and the size it named.
    address: usize,
    size: usize,
    /// The struct's bytes, read as the backend reads them, after the sibling's
    /// stores.
    bytes: Vec<u8>,
    /// The flags Detcore had recorded for the call when it was injected.
    recorded_flags: Option<CloneFlags>,
    /// What the calling thread's state held for a child with private memory
    /// when the call was injected (`staged_clone3_under`).
    under: Option<Vec<(usize, Vec<u8>)>>,
    /// The `set_tid` array the struct names, as the backend reads it (after
    /// the sibling's stores): its address and its entries.
    set_tid: Option<(usize, Vec<libc::pid_t>)>,
}

/// What a sibling thread of the guest does to the copies Detcore staged, after
/// Detcore committed them: before the backend reads the call, or, for the last,
/// after it has.
#[derive(Clone)]
enum Tamper {
    /// Stores these bytes at this offset of the staged struct.
    Struct(usize, Vec<u8>),
    /// Stores this entry at this index of the staged `set_tid` array, which
    /// the staged struct names.
    ArrayEntry(usize, libc::pid_t),
    /// Makes the page the staged struct lies in inaccessible, so that the
    /// backend cannot read the call (the kernel's `copy_from_user` faults).
    Unmap,
    /// Makes that page inaccessible once the backend has read the call.
    UnmapAfterRead,
    /// Stores these bytes at this offset of the staged struct before the backend
    /// reads the call, and puts back the bytes that were there once it has read
    /// it, still inside the call: a change that a read of the copies after the
    /// call cannot see.
    StoreThenPutBack(usize, Vec<u8>),
}

/// One `clone3` as the backend received it from the reserved-input page: an
/// image that Detcore wrote there, which no thread of the guest can write.
struct PageCall {
    /// Where the image put the struct, and the struct's bytes as the backend
    /// reads them from the image.
    address: usize,
    bytes: Vec<u8>,
    /// The entries of the `set_tid` array the struct names, read from the
    /// image: none where it names none.
    entries: Vec<libc::pid_t>,
}

/// A guest whose backend answers every `clone3` with `backend_result` (EAGAIN
/// unless a test says otherwise), after reading the call's `struct clone_args`,
/// and the array it names, where the call says they are, and whose sibling
/// thread rewrites the guest's own struct and array first.
struct Clone3Guest<'a> {
    config: &'a Config,
    global: &'a GlobalState,
    thread: crate::ThreadState,
    sender: Tid,
    /// The guest's own `struct clone_args`, longer than its 88 bytes where the
    /// call passes a longer one, and the `set_tid` array it names.
    args: Vec<u8>,
    tids: Box<[libc::pid_t; MAX_ENTRIES]>,
    /// The address and the size the call names, where they are not those of
    /// `args`.
    call_address: Option<usize>,
    call_size: Option<usize>,
    /// What the sibling stores into `args` and `tids` before the backend reads
    /// the call.
    sibling_stores: Option<[u8; ARGS_SIZE]>,
    sibling_tids: Option<Vec<libc::pid_t>>,
    /// A sibling that makes the page at this address readable, and stores
    /// these ids there, after Detcore has read the guest's array and before
    /// the backend does.
    sibling_maps: Option<(usize, Vec<libc::pid_t>)>,
    /// What a sibling does to the copies Detcore staged, which is all it can
    /// do to what the backend reads once the call names them.
    tamper: Vec<Tamper>,
    /// Whether a `Tamper::Unmap` has been done.
    unmapped: bool,
    /// The address and the bytes that a `Tamper::StoreThenPutBack` overwrote,
    /// to be put back once the backend has read the call.
    put_back: Option<(usize, Vec<u8>)>,
    /// What the backend answers the call.
    backend_result: Result<i64, Errno>,
    /// A value that the kernel stores through each of the struct's `pidfd`,
    /// `child_tid` and `parent_tid` pointers that the call's flags use
    /// (`CLONE_PIDFD`, `CLONE_CHILD_SETTID`, `CLONE_PARENT_SETTID`), as it
    /// does for a call that creates a task, and only for one: a call that
    /// fails stores nothing. A pointer whose flag is not set is left alone:
    /// the kernel never reads or writes it.
    kernel_writes: Option<u32>,
    /// The Tool's scratch: its bytes, its capacity, and whether committing to
    /// it succeeds.
    scratch: Box<[u8; 4096]>,
    scratch_capacity: usize,
    scratch_commit: Result<(), Errno>,
    stack_at: StackAt,
    /// How often Detcore asked for the scratch, and committed to it.
    checkouts: usize,
    commits: Arc<AtomicUsize>,
    commit_attempts: Arc<AtomicUsize>,
    injected: Vec<Injected>,
    /// The ids Detcore asked the global state to check against the run's
    /// earlier tasks (the reused-id refusal).
    checked_ids: Mutex<Vec<i32>>,
    /// The ids that the global state answers an earlier task of the run had
    /// (`ThreadIdRefused`), as for the pid of a reaped child.
    reused_ids: Vec<i32>,
    /// The reserved-input page of a backend that has one, as its owner and the
    /// task whose page it is: with it, a run that chooses the guest's IDs
    /// issues what a chosen-ID plan makes from the page.
    page: Option<(ReservedInputControl, InputTaskId)>,
    /// What the backend answers each call issued from the page, in order, and
    /// the last for every call after it.
    page_results: Vec<Result<i64, Errno>>,
    /// The calls issued from the page.
    page_calls: Vec<PageCall>,
    /// How often Detcore told the global state that a task has a host ID.
    host_ids_given: AtomicUsize,
}

impl Clone3Guest<'_> {
    /// The guest's stack pointer.
    fn stack_pointer(&self) -> usize {
        match &self.stack_at {
            StackAt::Arena => arena_rsp(&self.scratch),
            StackAt::Pointer(rsp) | StackAt::Lent(rsp) => *rsp,
            StackAt::Pages(pages, above) => pages.base + PAGE + above,
        }
    }

    /// The lowest address of the memory that stands for the guest's stack.
    fn stack_floor(&self) -> usize {
        match &self.stack_at {
            StackAt::Pages(pages, _) => pages.base,
            StackAt::Arena | StackAt::Pointer(_) | StackAt::Lent(_) => {
                self.scratch.as_ptr() as usize
            }
        }
    }

    /// The `clone3` the guest makes.
    fn clone3(&self) -> syscalls::Clone3 {
        let address = self.call_address.unwrap_or(self.args.as_ptr() as usize);
        let size = self.call_size.unwrap_or(self.args.len());
        syscalls::Clone3::new()
            .with_args(AddrMut::from_raw(address))
            .with_size(size)
    }

    /// The sibling's stores into the copies Detcore staged at `staged`: those
    /// that come before the backend reads the call, or, with `after_read`, the
    /// one that comes after.
    fn tamper_with_copies(&mut self, staged: usize, after_read: bool) {
        let mut memory = LocalMemory::new();
        if after_read && let Some((address, original)) = self.put_back.take() {
            memory
                .write_exact(AddrMut::<u8>::from_raw(address).unwrap(), &original)
                .expect("the sibling puts back what it overwrote");
        }
        let (now, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.tamper)
            .into_iter()
            .partition(|tamper| matches!(tamper, Tamper::UnmapAfterRead) == after_read);
        self.tamper = later;
        for tamper in now {
            match tamper {
                Tamper::Struct(offset, bytes) => memory
                    .write_exact(AddrMut::<u8>::from_raw(staged + offset).unwrap(), &bytes)
                    .expect("the sibling's store reaches the staged struct"),
                Tamper::StoreThenPutBack(offset, bytes) => {
                    let address = staged + offset;
                    let mut original = vec![0_u8; bytes.len()];
                    memory
                        .read_exact(Addr::<u8>::from_raw(address).unwrap(), &mut original)
                        .expect("the staged struct is readable");
                    memory
                        .write_exact(AddrMut::<u8>::from_raw(address).unwrap(), &bytes)
                        .expect("the sibling's store reaches the staged struct");
                    self.put_back = Some((address, original));
                }
                Tamper::ArrayEntry(index, entry) => {
                    let mut pointer = [0_u8; 8];
                    memory
                        .read_exact(
                            Addr::<u8>::from_raw(staged + SET_TID).unwrap(),
                            &mut pointer,
                        )
                        .expect("the staged struct is readable");
                    let address = u64::from_ne_bytes(pointer) as usize + index * 4;
                    memory
                        .write_exact(
                            AddrMut::<u8>::from_raw(address).unwrap(),
                            &entry.to_ne_bytes(),
                        )
                        .expect("the sibling's store reaches the staged array");
                }
                Tamper::Unmap | Tamper::UnmapAfterRead => {
                    let page = (staged & !(PAGE - 1)) as *mut libc::c_void;
                    assert_eq!(unsafe { libc::mprotect(page, PAGE, libc::PROT_NONE) }, 0);
                    self.unmapped = true;
                }
            }
        }
    }
}

#[reverie::tool]
impl GlobalRPC<GlobalState> for Clone3Guest<'_> {
    async fn send_rpc(
        &self,
        message: <GlobalState as GlobalTool>::Request,
    ) -> <GlobalState as GlobalTool>::Response {
        let mut request = &message.2;
        while let GlobalRequest::WithForwardedCount(_, inner) = request {
            request = &**inner;
        }
        // An id an earlier task had: the global state says so.
        if let GlobalRequest::ThreadIdRefused(id) = request
            && self.reused_ids.contains(&id.as_raw())
        {
            self.checked_ids.lock().unwrap().push(id.as_raw());
            return (None, GlobalResponse::ThreadIdRefused(true));
        }
        match request {
            GlobalRequest::ThreadIdRefused(id) => {
                self.checked_ids.lock().unwrap().push(id.as_raw())
            }
            GlobalRequest::GaveHostId => {
                self.host_ids_given.fetch_add(1, Ordering::SeqCst);
            }
            // Stops at the real named-refusal boundary, before its process
            // exit; the test inspects the reason.
            GlobalRequest::PolicyRefusal(reason) => {
                std::panic::panic_any(PolicyRefused(reason.clone()))
            }
            _ => {}
        }
        self.global.receive_rpc(self.sender, message).await
    }
    fn config(&self) -> &Config {
        self.config
    }
}

#[reverie::tool]
impl Guest<Detcore> for Clone3Guest<'_> {
    type Memory = LocalMemory;
    type Stack = ArenaStack;

    fn tid(&self) -> Tid {
        self.sender
    }
    fn pid(&self) -> Tid {
        self.sender
    }
    fn ppid(&self) -> Option<Tid> {
        None
    }
    fn memory(&self) -> Self::Memory {
        LocalMemory::new()
    }
    fn thread_state(&self) -> &crate::ThreadState {
        &self.thread
    }
    fn thread_state_mut(&mut self) -> &mut crate::ThreadState {
        &mut self.thread
    }
    async fn regs(&mut self) -> libc::user_regs_struct {
        let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
        let top = self.stack_pointer();
        #[cfg(target_arch = "x86_64")]
        {
            regs.rsp = top as u64;
        }
        #[cfg(target_arch = "aarch64")]
        {
            regs.sp = top as u64;
        }
        regs
    }
    async fn stack(&mut self) -> Self::Stack {
        // A backend's stack scratch starts its allocations below the red zone
        // under the stack pointer that `regs` gives.
        self.checkouts += 1;
        let top = match &self.stack_at {
            // An arena of the backend's own starts at its end, wherever the
            // guest's stack pointer is.
            StackAt::Lent(_) => arena_rsp(&self.scratch),
            _ => self.stack_pointer().saturating_sub(RED_ZONE),
        };
        ArenaStack {
            floor: self.stack_floor(),
            top,
            sp: top,
            capacity: self.scratch_capacity,
            writes: Vec::new(),
            commit: self.scratch_commit,
            commits: self.commits.clone(),
            attempts: self.commit_attempts.clone(),
        }
    }
    async fn daemonize(&mut self) {
        panic!("a clone3 must not daemonize")
    }
    async fn inject<S: SyscallInfo>(&mut self, call: S) -> Result<i64, Errno> {
        // The clone gate reads the caller's effective capability set
        // before a clean namespace clone3; this caller holds every
        // capability, so the gate passes and the call goes on as the
        // scenario asks.
        if call.number() == syscalls::Sysno::capget {
            let (_, raw) = call.into_parts();
            let data = AddrMut::<u8>::from_raw(raw.arg1).expect("capget data");
            LocalMemory::new()
                .write_exact(data, &[0xff; 24])
                .expect("capget data is writable");
            return Ok(0);
        }
        assert_eq!(call.number(), syscalls::Sysno::clone3);
        let (_, raw) = call.into_parts();
        // The sibling's stores land here: after Detcore has read the struct
        // and its array, before the backend does.
        if let Some(stores) = self.sibling_stores {
            self.args[..ARGS_SIZE].copy_from_slice(&stores);
        }
        if let Some(tids) = &self.sibling_tids {
            self.tids[..tids.len()].copy_from_slice(tids);
        }
        if let Some((address, entries)) = self.sibling_maps.take() {
            let page = (address & !(PAGE - 1)) as *mut libc::c_void;
            assert_eq!(
                unsafe { libc::mprotect(page, PAGE, libc::PROT_READ | libc::PROT_WRITE) },
                0
            );
            let ids: Vec<u8> = entries.iter().flat_map(|id| id.to_ne_bytes()).collect();
            LocalMemory::new()
                .write_exact(AddrMut::<u8>::from_raw(address).unwrap(), &ids)
                .expect("the sibling's store reaches the page it mapped");
        }
        self.tamper_with_copies(raw.arg0, false);
        let mut memory = LocalMemory::new();
        let mut bytes = vec![0_u8; raw.arg1];
        if memory
            .read_exact(Addr::<u8>::from_raw(raw.arg0).unwrap(), &mut bytes)
            .is_err()
        {
            assert!(self.unmapped, "the backend reads the struct the call names");
            // The kernel's `copy_from_user` fails.
            self.injected.push(Injected {
                address: raw.arg0,
                size: raw.arg1,
                bytes: Vec::new(),
                recorded_flags: self.thread.clone_flags,
                under: self.thread.staged_clone3_under.clone(),
                set_tid: None,
            });
            return Err(Errno::EFAULT);
        }
        // Where the struct the backend read names an array, the backend reads
        // that, as the kernel does.
        let named = (bytes.len() >= SET_TID_SIZE + 8)
            .then(|| (word_at(&bytes, SET_TID), word_at(&bytes, SET_TID_SIZE)))
            .filter(|&(address, count)| address != 0 && (1..=MAX_ENTRIES as u64).contains(&count));
        // The array is read as `copy_from_user` reads it: a read that fails is
        // the kernel's EFAULT, and no task is created.
        let mut array_faults = false;
        let set_tid = named.and_then(|(address, count)| {
            let mut raw_entries = vec![0_u8; count as usize * std::mem::size_of::<libc::pid_t>()];
            if memory
                .read_exact(
                    Addr::<u8>::from_raw(address as usize).unwrap(),
                    &mut raw_entries,
                )
                .is_err()
            {
                array_faults = true;
                return None;
            }
            let entries = raw_entries
                .as_chunks::<{ std::mem::size_of::<libc::pid_t>() }>()
                .0
                .iter()
                .map(|entry| libc::pid_t::from_ne_bytes(*entry))
                .collect();
            Some((address as usize, entries))
        });
        // The kernel's own stores, through the pointers of the struct it read
        // that its flags use, once it has created the task: a call that fails
        // stores nothing.
        if !array_faults
            && self.backend_result.is_ok()
            && let Some(value) = self.kernel_writes
        {
            let flags = word_at(&bytes, 0);
            for (offset, used) in [
                (PIDFD, flags & PIDFD_FLAG != 0),
                (CHILD_TID, flags & CHILD_SETTID != 0),
                (PARENT_TID, flags & PARENT_SETTID != 0),
            ] {
                if !used || bytes.len() < offset + 8 {
                    continue;
                }
                if let Some(address) = AddrMut::<u8>::from_raw(word_at(&bytes, offset) as usize) {
                    let _ = memory.write_exact(address, &value.to_ne_bytes());
                }
            }
        }
        self.injected.push(Injected {
            address: raw.arg0,
            size: raw.arg1,
            bytes,
            recorded_flags: self.thread.clone_flags,
            under: self.thread.staged_clone3_under.clone(),
            set_tid,
        });
        if array_faults {
            // The kernel's read of the array failed: no task was created.
            return Err(Errno::EFAULT);
        }
        // A sibling that unmaps the page once the kernel has read it.
        self.tamper_with_copies(raw.arg0, true);
        self.backend_result
    }
    async fn inject_observed<S: SyscallInfo>(
        &mut self,
        call: S,
        receipt: PhysicalInjectionReceipt,
    ) -> Result<Result<i64, Errno>, InputInjectionError> {
        let (control, task) = self.page.clone().expect("a guest that has a page");
        let (number, args) = call.into_parts();
        control.backend_bind_injection(
            &receipt,
            task,
            number as u64,
            [
                args.arg0 as u64,
                args.arg1 as u64,
                args.arg2 as u64,
                args.arg3 as u64,
                args.arg4 as u64,
                args.arg5 as u64,
            ],
        )?;
        control.backend_issued(receipt.id())?;
        let result = <Self as Guest<Detcore>>::inject(self, Syscall::from_raw(number, args)).await;
        if result.is_ok() {
            // A mock numeric ID is not a native retained birth.
            control.backend_unknown_outcome(receipt.id())?;
        } else {
            control.backend_no_child(receipt.id())?;
        }
        Ok(result)
    }
    fn reserved_input_control(&self) -> Option<ReservedInputControl> {
        self.page.as_ref().map(|(control, _)| control.clone())
    }
    fn reserved_input_task(&self) -> Option<InputTaskId> {
        self.page.as_ref().map(|(_, task)| *task)
    }
    async fn inject_staged_input<S: SyscallInfo>(
        &mut self,
        call: S,
        scope: &InputOperationScope,
        image: ReservedInputImage,
        receipt: PhysicalInjectionReceipt,
    ) -> Result<Result<i64, Errno>, InputInjectionError> {
        let (control, _) = self.page.clone().expect("a guest that has a page");
        control.backend_begin_preparation(&receipt, scope, image.clone())?;
        if let Err(error) = control.backend_prepared_stopped(receipt.id()) {
            // The page holds an exposure: nothing was written or issued.
            control.backend_settled_not_run(receipt.id())?;
            return Err(error.into());
        }
        control.backend_initializing(receipt.id())?;
        // Scripted transport only: the real backend reads these bytes through
        // the stopped guest before it issues its call.
        control.backend_verified_image(receipt.id(), image.bytes())?;
        control.backend_issued(receipt.id())?;
        let (number, raw) = call.into_parts();
        assert_eq!(number, syscalls::Sysno::clone3);
        // A sibling's stores land here, as on a call issued from copies in the
        // guest's memory: after Detcore has read the struct and its array. The
        // page is no memory of the guest's, so they reach nothing it holds.
        if let Some(stores) = self.sibling_stores {
            self.args[..ARGS_SIZE].copy_from_slice(&stores);
        }
        if let Some(tids) = &self.sibling_tids {
            self.tids[..tids.len()].copy_from_slice(tids);
        }
        // The backend reads the struct, and the array it names, from the image,
        // as the kernel reads them.
        let mut bytes = vec![0_u8; raw.arg1];
        assert!(
            image.read(raw.arg0 as u64, &mut bytes),
            "the call names a struct in the page's image"
        );
        let named = (bytes.len() >= SET_TID_SIZE + 8)
            .then(|| (word_at(&bytes, SET_TID), word_at(&bytes, SET_TID_SIZE)))
            .filter(|&(address, count)| address != 0 && (1..=MAX_ENTRIES as u64).contains(&count));
        let entries = named.map_or_else(Vec::new, |(address, count)| {
            let mut raw_entries = vec![0_u8; count as usize * std::mem::size_of::<libc::pid_t>()];
            assert!(
                image.read(address, &mut raw_entries),
                "the struct names an array in the page's image"
            );
            raw_entries
                .as_chunks::<{ std::mem::size_of::<libc::pid_t>() }>()
                .0
                .iter()
                .map(|entry| libc::pid_t::from_ne_bytes(*entry))
                .collect()
        });
        self.page_calls.push(PageCall {
            address: raw.arg0,
            bytes,
            entries,
        });
        let result = if self.page_results.len() > 1 {
            self.page_results.remove(0)
        } else {
            self.page_results
                .first()
                .copied()
                .unwrap_or(Err(Errno::EAGAIN))
        };
        if result.is_ok() {
            // A mock numeric ID is not a native retained birth.
            control.backend_unknown_outcome(receipt.id())?;
        } else {
            control.backend_no_child(receipt.id())?;
        }
        Ok(result)
    }
    async fn tail_inject<S: SyscallInfo>(&mut self, _: S) -> reverie::Never {
        panic!("a clone3 must not retire a live guest")
    }
    fn set_timer(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
        panic!("a clone3 must not replace the timer")
    }
    fn set_timer_precise(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
        panic!("a clone3 must not replace the timer")
    }
    fn read_clock(&mut self) -> Result<u64, Error> {
        panic!("a clone3 must not sample the clock")
    }
}

/// What `handle_clone_family` did with one guest `clone3`.
struct Run {
    /// The struct the guest passed (with its `set_tid` fields naming the
    /// guest's own array, if it has one), and where its own struct and array
    /// were.
    asked: [u8; ARGS_SIZE],
    address: usize,
    tids_address: usize,
    result: Result<i64, Error>,
    injected: Vec<Injected>,
    /// The ids Detcore had the global state check.
    checked_ids: Vec<i32>,
    /// Whether the handler began its bookkeeping of a child: the thread's
    /// once-only record of its external parent, the first step of it, was
    /// made.
    bookkeeping_begun: bool,
    /// The calls issued from the reserved-input page, and how often Detcore
    /// asked for the guest's scratch, tried to commit to it, and did.
    page_calls: Vec<PageCall>,
    checkouts: usize,
    commit_attempts: usize,
    commits: usize,
}

/// What `inject_clone_family` did with one guest `clone3`.
struct Injection {
    /// What it did, or `None` where it ended the run by policy.
    outcome: Option<CloneInjection>,
    /// Why it ended the run by policy, where it did.
    policy_refusal: Option<String>,
    injected: Vec<Injected>,
    /// The Tool's scratch after the call: the guest's stack below its stack
    /// pointer, where the copies were staged.
    scratch: Vec<u8>,
    /// How often Detcore asked for the scratch, and committed to it.
    checkouts: usize,
    commits: usize,
    /// How often it tried to commit, the commits that failed included.
    commit_attempts: usize,
    /// Where the guest's own struct and array were.
    address: usize,
    tids_address: usize,
    /// The guest's stack, which a test can read after the call.
    stack_at: StackAt,
    /// The calls issued from the reserved-input page.
    page_calls: Vec<PageCall>,
    /// How often Detcore told the global state that a task has a host ID.
    host_ids_given: usize,
    /// What the thread's state held for a child with private memory once the
    /// call had returned.
    under_after: Option<Vec<(usize, Vec<u8>)>>,
}

/// A guest `clone3`, the sibling thread that rewrites its arguments, and the
/// backend it runs on.
struct Scenario {
    asked: [u8; ARGS_SIZE],
    /// The guest's struct is this long, its bytes past the first 88 zero but
    /// for one of them.
    longer: Option<(usize, Option<usize>)>,
    call_address: Option<usize>,
    call_size: Option<usize>,
    set_tid: Option<Vec<libc::pid_t>>,
    sibling_stores: Option<[u8; ARGS_SIZE]>,
    sibling_tids: Option<Vec<libc::pid_t>>,
    sibling_maps: Option<(usize, Vec<libc::pid_t>)>,
    tamper: Vec<Tamper>,
    backend_result: Result<i64, Errno>,
    kernel_writes: Option<u32>,
    scratch: Box<[u8; 4096]>,
    scratch_capacity: usize,
    scratch_commit: Result<(), Errno>,
    stack_at: StackAt,
    /// The run is one in which Detcore chooses the guest's IDs, whose plan for
    /// a call that every kernel refuses issues the guest's own call.
    chosen_ids: bool,
    /// The run sequentializes its threads, and the host's mappings describe
    /// the guest's thread (the ptrace backend's).
    sequentialized: bool,
    host_maps: bool,
    /// How `inject_clone_family` is asked to issue the call.
    plan: Option<ClonePlan>,
    /// The backend has the reserved-input page, and answers the calls issued
    /// from it as these say (in order, the last for every call after).
    page: Option<Vec<Result<i64, Errno>>>,
    /// An earlier call left the page exposed, so that it can hold no call.
    page_exposed: bool,
    /// The ids the global state answers an earlier task of the run had.
    reused_ids: Vec<i32>,
    /// The run plans the call as it does for a guest that is this process
    /// ([`Scenario::planned_here`]).
    plans_here: bool,
}

impl Scenario {
    /// A guest `clone3` that names `asked`, no sibling, a scratch that holds
    /// whatever is staged in it, and a stack pointer at the end of it.
    fn new(asked: [u8; ARGS_SIZE]) -> Self {
        Self {
            asked,
            longer: None,
            call_address: None,
            call_size: None,
            set_tid: None,
            sibling_stores: None,
            sibling_tids: None,
            sibling_maps: None,
            tamper: Vec::new(),
            backend_result: Err(Errno::EAGAIN),
            kernel_writes: None,
            scratch: Box::new([0; 4096]),
            scratch_capacity: 4096,
            scratch_commit: Ok(()),
            stack_at: StackAt::Arena,
            chosen_ids: false,
            sequentialized: true,
            host_maps: false,
            plan: None,
            page: None,
            page_exposed: false,
            reused_ids: Vec::new(),
            plans_here: false,
        }
    }

    /// The guest's struct names this `set_tid` array, which the guest owns.
    fn with_set_tid(mut self, entries: &[libc::pid_t]) -> Self {
        self.set_tid = Some(entries.to_vec());
        self
    }

    /// [`Self::with_set_tid`], if there are `entries`.
    fn with_set_tid_if(self, entries: Option<&[libc::pid_t]>) -> Self {
        match entries {
            Some(entries) => self.with_set_tid(entries),
            None => self,
        }
    }

    /// A sibling stores `stores` over the guest's struct after Detcore has
    /// read it.
    fn sibling_stores(mut self, stores: [u8; ARGS_SIZE]) -> Self {
        self.sibling_stores = Some(stores);
        self
    }

    /// A sibling stores `entries` over the guest's array after Detcore has
    /// read it.
    fn sibling_tids(mut self, entries: &[libc::pid_t]) -> Self {
        self.sibling_tids = Some(entries.to_vec());
        self
    }

    /// A sibling makes the page at `address`, where the guest's array is,
    /// readable and stores `entries` there, after Detcore has read the array
    /// and before the backend does.
    fn sibling_maps(mut self, address: usize, entries: &[libc::pid_t]) -> Self {
        self.sibling_maps = Some((address, entries.to_vec()));
        self
    }

    /// A sibling does `tamper` to the copies Detcore staged, once they are
    /// committed and before the backend reads them.
    fn tamper(mut self, tamper: Tamper) -> Self {
        self.tamper.push(tamper);
        self
    }

    /// The backend answers the call with `result`.
    fn backend_result(mut self, result: Result<i64, Errno>) -> Self {
        self.backend_result = result;
        self
    }

    /// The kernel stores `value` through each pointer of the struct it reads
    /// that the call's flags use.
    fn kernel_writes(mut self, value: u32) -> Self {
        self.kernel_writes = Some(value);
        self
    }

    /// The guest's struct is `size` bytes long, the bytes past the first 88
    /// zero but for a nonzero one at `nonzero_at`, and the call names that
    /// size.
    fn longer(mut self, size: usize, nonzero_at: Option<usize>) -> Self {
        self.longer = Some((size, nonzero_at));
        self
    }

    /// The call names a struct at `address`, not the guest's own.
    fn names_address(mut self, address: usize) -> Self {
        self.call_address = Some(address);
        self
    }

    /// The call names a struct of `size` bytes, whatever the guest's is.
    fn names_size(mut self, size: usize) -> Self {
        self.call_size = Some(size);
        self
    }

    /// The Tool's scratch is `scratch`, whose address the guest's struct can
    /// name.
    fn scratch(mut self, scratch: Box<[u8; 4096]>) -> Self {
        self.scratch = scratch;
        self
    }

    /// The Tool's scratch holds `byte` throughout, so that what is put back
    /// under the copies shows.
    fn scratch_filled(mut self, byte: u8) -> Self {
        self.scratch = Box::new([byte; 4096]);
        self
    }

    /// Committing to the Tool's scratch gives `commit`; a commit that fails has
    /// written the copies first.
    fn scratch_commit(mut self, commit: Result<(), Errno>) -> Self {
        self.scratch_commit = commit;
        self
    }

    /// The Tool's scratch holds at most `bytes` bytes.
    fn scratch_capacity(mut self, bytes: usize) -> Self {
        self.scratch_capacity = bytes;
        self
    }

    /// The guest's stack pointer is `rsp`, which has no memory below it that
    /// the test uses.
    fn stack_pointer(mut self, rsp: usize) -> Self {
        self.stack_at = StackAt::Pointer(rsp);
        self
    }

    /// The guest's stack pointer is `rsp`, and the backend lends an arena of
    /// its own, the scenario's scratch, which the copies are staged in from its
    /// end, wherever `rsp` is.
    fn with_lent_arena(mut self, rsp: usize) -> Self {
        self.stack_at = StackAt::Lent(rsp);
        self
    }

    /// The guest's stack is two pages with these protections, its stack
    /// pointer `above` bytes above the boundary between them.
    fn stack_in_pages(mut self, protections: [libc::c_int; 2], above: usize) -> Self {
        self.stack_at = StackAt::Pages(Pages::new(protections[0], protections[1]), above);
        self
    }

    /// The guest's stack is two pages of a memfd that is mapped a second time
    /// (`pages.twin`), its stack pointer `above` bytes above the boundary
    /// between them.
    fn stack_in_shared_pages(mut self, pages: Pages, above: usize) -> Self {
        self.stack_at = StackAt::Pages(pages, above);
        self
    }

    /// The run is one in which Detcore chooses the guest's IDs
    /// (`--no-namespace`), which plans every call, a struct that every kernel
    /// refuses included, before it is issued.
    fn chosen_ids(mut self) -> Self {
        self.chosen_ids = true;
        self
    }

    /// The run sequentializes its threads: the caller holds its turn from the
    /// commit of the copies to the return of the call.
    fn sequentialized(mut self) -> Self {
        self.sequentialized = true;
        self
    }

    /// The run does not sequentialize its threads (`--no-sequentialize-threads`,
    /// `--strace-only`): a sibling thread of the guest can run at any time, the
    /// call included.
    fn unsequentialized(mut self) -> Self {
        self.sequentialized = false;
        self
    }

    /// The host's mappings describe the guest's thread, as on the ptrace
    /// backend: this process's, whose thread the guest stands for.
    fn host_maps(mut self) -> Self {
        self.host_maps = true;
        self
    }

    /// `inject_clone_family` is asked to issue the call as `plan` says.
    fn plan(mut self, plan: ClonePlan) -> Self {
        self.plan = Some(plan);
        self
    }

    /// The backend has the reserved-input page, which a run that chooses the
    /// guest's IDs issues what a chosen-ID plan makes from, and answers the
    /// calls issued from it with `results`, in order, the last for every call
    /// after it.
    fn with_page(mut self, results: &[Result<i64, Errno>]) -> Self {
        self.page = Some(results.to_vec());
        self
    }

    /// An earlier call left the page exposed: it can hold no call.
    fn page_exposed(mut self) -> Self {
        self.page_exposed = true;
        self
    }

    /// The global state answers that each of `ids` is an earlier task's, as it
    /// does for the pid of a reaped child or the tid of an exited thread.
    fn reusing(mut self, ids: &[i32]) -> Self {
        self.reused_ids = ids.to_vec();
        self
    }

    /// The guest is this process, and the run plans the call itself, as it
    /// does for a guest whose PID namespace and seccomp filters it can read:
    /// `plan_clone_id` reads them from the host's `/proc`, which describes this
    /// process, and the filters it runs under (as many as a sandbox put there)
    /// are the ones the run says Hermit runs under.
    fn planned_here(mut self) -> Self {
        self.host_maps = true;
        self.plans_here = true;
        self
    }

    /// The guest, which borrows `world`, and the struct it passes (with its
    /// `set_tid` fields naming the guest's own array, if it has one).
    fn guest(self, world: &World) -> (Clone3Guest<'_>, [u8; ARGS_SIZE]) {
        let mut thread = crate::ThreadState::new(world.process, &world.config, ());
        thread.detpid = Some(world.process);
        let mut tids = Box::new([0 as libc::pid_t; MAX_ENTRIES]);
        let mut asked = self.asked;
        if let Some(entries) = &self.set_tid {
            tids[..entries.len()].copy_from_slice(entries);
            asked[SET_TID..SET_TID + 8].copy_from_slice(&(tids.as_ptr() as u64).to_ne_bytes());
            asked[SET_TID_SIZE..SET_TID_SIZE + 8]
                .copy_from_slice(&(entries.len() as u64).to_ne_bytes());
        }
        let mut args = asked.to_vec();
        if let Some((size, nonzero_at)) = self.longer {
            args.resize(size, 0);
            if let Some(at) = nonzero_at {
                args[at] = 0xff;
            }
        }
        let page = self.page.as_ref().map(|_| {
            let (control, task) = reserved_page(world.process.as_raw());
            if self.page_exposed {
                control
                    .add_exposure(InputExposure {
                        target: InputTarget::Unknown,
                        cause: "clone-lifecycle-unverified".into(),
                    })
                    .unwrap();
            }
            (control, task)
        });
        let guest = Clone3Guest {
            config: &world.config,
            global: &world.global,
            thread,
            sender: Tid::from_raw(world.process.as_raw()),
            args,
            tids,
            call_address: self.call_address,
            call_size: self.call_size,
            sibling_stores: self.sibling_stores,
            sibling_tids: self.sibling_tids,
            sibling_maps: self.sibling_maps,
            tamper: self.tamper,
            unmapped: false,
            put_back: None,
            backend_result: self.backend_result,
            kernel_writes: self.kernel_writes,
            scratch: self.scratch,
            scratch_capacity: self.scratch_capacity,
            scratch_commit: self.scratch_commit,
            stack_at: self.stack_at,
            checkouts: 0,
            commits: Arc::new(AtomicUsize::new(0)),
            commit_attempts: Arc::new(AtomicUsize::new(0)),
            injected: Vec::new(),
            checked_ids: Mutex::new(Vec::new()),
            reused_ids: self.reused_ids,
            page,
            page_results: self.page.unwrap_or_default(),
            page_calls: Vec::new(),
            host_ids_given: AtomicUsize::new(0),
        };
        (guest, asked)
    }

    /// The world this scenario runs in.
    async fn world(&self) -> World {
        World::build(
            self.chosen_ids,
            self.sequentialized,
            self.host_maps,
            self.plans_here,
        )
        .await
    }

    /// The guest's call, handled as `handle_clone_family` handles it.
    async fn run(self) -> Run {
        let world = self.world().await;
        let tool = Detcore::new(Tid::from_raw(world.process.as_raw()), &world.config);
        let (mut guest, asked) = self.guest(&world);
        let address = guest.args.as_ptr() as usize;
        let tids_address = guest.tids.as_ptr() as usize;
        let clone = guest.clone3();
        let result = tool
            .handle_clone_family(&mut guest, CloneFamily::Clone3(clone))
            .await;
        let bookkeeping_begun = guest.thread.external_parent_checked;
        Run {
            asked,
            address,
            tids_address,
            result,
            injected: guest.injected,
            checked_ids: guest.checked_ids.into_inner().unwrap(),
            bookkeeping_begun,
            page_calls: guest.page_calls,
            checkouts: guest.checkouts,
            commit_attempts: guest.commit_attempts.load(Ordering::SeqCst),
            commits: guest.commits.load(Ordering::SeqCst),
        }
    }

    /// The guest's call, handled as `handle_clone_family` handles it, where
    /// that ends the run by policy: the reason it reports, and the calls the
    /// backend received before.
    async fn run_ending_by_policy(self) -> (String, Vec<Injected>) {
        let world = self.world().await;
        let tool = Detcore::new(Tid::from_raw(world.process.as_raw()), &world.config);
        let (mut guest, _) = self.guest(&world);
        let clone = guest.clone3();
        let handled = std::panic::AssertUnwindSafe(
            tool.handle_clone_family(&mut guest, CloneFamily::Clone3(clone)),
        )
        .catch_unwind()
        .await;
        match handled {
            Err(payload) => match payload.downcast::<PolicyRefused>() {
                Ok(refused) => (refused.0, guest.injected),
                Err(other) => std::panic::resume_unwind(other),
            },
            Ok(result) => panic!("the call did not end the run by policy: {result:?}"),
        }
    }

    /// What `inject_clone_family` makes of the guest's call, whose struct and
    /// array are read as `handle_clone_family` reads them, and the calls the
    /// backend received.
    async fn injection(self) -> (CloneInjection, Vec<Injected>) {
        let injection = self.inject().await;
        (
            injection.outcome.expect("the call ended the run by policy"),
            injection.injected,
        )
    }

    /// [`Self::injection`], and what else there is to see of it: the scratch
    /// after the call, how often it was used, and the end of the run by
    /// policy, which a test catches where it is made.
    async fn inject(mut self) -> Injection {
        let world = self.world().await;
        let tool = Detcore::new(Tid::from_raw(world.process.as_raw()), &world.config);
        let plan = self.plan.take().unwrap_or(ClonePlan::Kernel);
        let (mut guest, _) = self.guest(&world);
        let address = guest.args.as_ptr() as usize;
        let tids_address = guest.tids.as_ptr() as usize;
        let clone = guest.clone3();
        let memory = guest.memory();
        let witness = FaultWitness::for_backend(&world.config.backend, guest.tid().as_raw());
        let read = read_clone_args(&memory, witness, &clone);
        let set_tid = read_clone3_set_tid(&memory, witness, &read);
        let flags = read
            .field(0)
            .map_or_else(CloneFlags::empty, CloneFlags::from_bits_truncate);
        let reads = CloneReads {
            clone3: Some(&read),
            set_tid: set_tid.as_ref(),
        };
        let outcome = std::panic::AssertUnwindSafe(tool.inject_clone_family(
            &mut guest,
            CloneFamily::Clone3(clone),
            flags,
            reads,
            plan,
        ))
        .catch_unwind()
        .await;
        let (outcome, policy_refusal) = match outcome {
            Ok(outcome) => (Some(outcome), None),
            Err(payload) => match payload.downcast::<PolicyRefused>() {
                Ok(refused) => (None, Some(refused.0)),
                Err(other) => std::panic::resume_unwind(other),
            },
        };
        Injection {
            outcome,
            policy_refusal,
            injected: guest.injected,
            scratch: guest.scratch.to_vec(),
            checkouts: guest.checkouts,
            commits: guest.commits.load(Ordering::SeqCst),
            commit_attempts: guest.commit_attempts.load(Ordering::SeqCst),
            address,
            tids_address,
            stack_at: guest.stack_at,
            page_calls: guest.page_calls,
            host_ids_given: guest.host_ids_given.load(Ordering::SeqCst),
            under_after: guest.thread.staged_clone3_under.clone(),
        }
    }

    /// What `inject_clone_family` makes of the guest's call when no read of its
    /// arguments was made, and the calls the backend received.
    async fn injection_without_a_read(self) -> (CloneInjection, Vec<Injected>) {
        let world = self.world().await;
        let tool = Detcore::new(Tid::from_raw(world.process.as_raw()), &world.config);
        let (mut guest, _) = self.guest(&world);
        let clone = guest.clone3();
        let reads = CloneReads {
            clone3: None,
            set_tid: None,
        };
        let injection = tool
            .inject_clone_family(
                &mut guest,
                CloneFamily::Clone3(clone),
                CloneFlags::empty(),
                reads,
                ClonePlan::Kernel,
            )
            .await;
        (injection, guest.injected)
    }
}

/// What a run needs beside its guest, which borrows it.
struct World {
    process: DetPid,
    config: Config,
    global: GlobalState,
}

impl World {
    /// A run whose threads are sequentialized only if `sequentialized` (a
    /// sibling can run during the call only without), with the guest's IDs
    /// chosen by Detcore if `chosen_ids`. That mode needs sequentialized
    /// threads, so without them the combination is not one a real run has: it
    /// is made only to reach what the mode plans for a call. With `host_maps`
    /// the host's mappings describe the guest's thread, as on the ptrace
    /// backend, which this process's do for the thread the guest stands for.
    /// With `plans_here` the run says it runs under the seccomp filters this
    /// process runs under, so that the planning of a call, which counts the
    /// guest's, finds none of its own.
    async fn build(
        chosen_ids: bool,
        sequentialized: bool,
        host_maps: bool,
        plans_here: bool,
    ) -> Self {
        let mut config = Config {
            sequentialize_threads: sequentialized,
            ..Config::default()
        };
        if plans_here {
            config.inherited_seccomp = detcore_model::config::InheritedSeccomp::measure();
        }
        if chosen_ids {
            config.guest_ids = detcore_model::pid::GuestIds::Chosen {
                base: 5000,
                refuse_host_ids: false,
            };
        }
        // Where no host `/proc` entry describes this double's thread, which
        // Detcore would read for the faults of a range it cannot read, and for
        // the capabilities of a `set_tid` caller, it is not asked.
        config.backend.host_task_reads_reach_guest_threads = host_maps;
        let global = GlobalState::init_global_state(&config).await;
        let process = if host_maps {
            DetPid::from_raw(std::process::id() as i32)
        } else {
            DetPid::from_raw(31)
        };
        Self {
            process,
            config,
            global,
        }
    }
}

/// The one `clone3` the backend received, which, with Detcore's record of it,
/// must agree: the flags Detcore recorded, less `CLONE_UNTRACED`, which it
/// clears from the call it makes, are the flags of the call the backend ran.
fn assert_one_call(run: &Run) -> &Injected {
    assert!(
        matches!(run.result, Err(Error::Errno(Errno::EAGAIN))),
        "{:?}",
        run.result
    );
    let [call] = run.injected.as_slice() else {
        panic!("the backend received {} calls", run.injected.len());
    };
    let recorded = call
        .recorded_flags
        .expect("Detcore records the flags of the clone it injects")
        .bits();
    assert_eq!(
        recorded & !UNTRACED,
        flags_of(&call.bytes),
        "Detcore recorded flags {recorded:#x} for a clone3 whose backend ran flags {:#x}",
        flags_of(&call.bytes)
    );
    call
}

/// [`assert_one_call`], and the call ran the struct `ran`.
fn assert_ran<'a>(run: &'a Run, ran: &[u8; ARGS_SIZE]) -> &'a Injected {
    let call = assert_one_call(run);
    assert_eq!(
        call.bytes,
        ran.to_vec(),
        "the struct clone_args the backend ran (it read {} bytes at {:#x})",
        call.size,
        call.address
    );
    call
}

/// [`assert_one_call`], and the call ran the guest's struct with only its
/// `set_tid` pointer changed, as `set_tid` entries, which are those the
/// backend read: the struct and the array come from copies, never the
/// guest's own.
fn assert_ran_from_copies<'a>(run: &'a Run, ran: &[u8; ARGS_SIZE]) -> &'a Injected {
    let call = assert_one_call(run);
    assert_eq!(
        call.bytes[..SET_TID],
        ran[..SET_TID],
        "the fields before set_tid"
    );
    assert_eq!(
        call.bytes[SET_TID + 8..],
        ran[SET_TID + 8..],
        "the fields after set_tid"
    );
    let (address, _) = call.set_tid.as_ref().expect("the backend read an array");
    assert_eq!(word_at(&call.bytes, SET_TID), *address as u64);
    assert_ne!(call.address, run.address, "the struct is the guest's own");
    assert_ne!(*address, run.tids_address, "the array is the guest's own");
    call
}

/// Nothing reached the backend: no call was issued, from a copy or from the
/// guest's own struct.
fn assert_not_issued(injected: &[Injected], what: &str) {
    assert!(
        injected.is_empty(),
        "{what}: the backend received {} calls",
        injected.len()
    );
}

/// The one call `injection` issued, which the backend refused, as the double
/// does every call.
fn issued<'a>(injection: &CloneInjection, injected: &'a [Injected], what: &str) -> &'a Injected {
    assert!(
        matches!(injection, CloneInjection::Ran(Err(Errno::EAGAIN))),
        "{what}: {injection:?}"
    );
    let [call] = injected else {
        panic!("{what}: the backend received {} calls", injected.len());
    };
    call
}

/// The one call `injection` issued, which the backend answered by creating the
/// task 4242 (`Scenario::backend_result(Ok(4242))`).
fn created<'a>(injection: &CloneInjection, injected: &'a [Injected], what: &str) -> &'a Injected {
    assert!(
        matches!(injection, CloneInjection::Ran(Ok(4242))),
        "{what}: {injection:?}"
    );
    let [call] = injected else {
        panic!("{what}: the backend received {} calls", injected.len());
    };
    call
}

/// `injection` is a refusal by name, and nothing reached the backend: its
/// errno, and the reason it names.
fn refusal(injection: CloneInjection, injected: &[Injected], what: &str) -> (Errno, String) {
    assert_not_issued(injected, what);
    match injection {
        CloneInjection::Refused { errno, reason } => (errno, reason),
        other => panic!("{what}: not refused by name: {other:?}"),
    }
}

/// `injection` is the answer of a call that is not issued where threads are not
/// sequentialized, and nothing reached the backend: its errno, and the reason it
/// names.
fn unavailable(injection: CloneInjection, injected: &[Injected], what: &str) -> (Errno, String) {
    assert_not_issued(injected, what);
    match injection {
        CloneInjection::Unavailable { errno, reason } => (errno, reason),
        other => panic!("{what}: not answered as unavailable: {other:?}"),
    }
}

/// `injection` is Linux's answer, decided from the one read, and nothing
/// reached the backend: its errno.
fn answer(injection: CloneInjection, injected: &[Injected], what: &str) -> Errno {
    assert_not_issued(injected, what);
    match injection {
        CloneInjection::Answered(errno) => errno,
        other => panic!("{what}: not answered: {other:?}"),
    }
}

/// The whole call ended with the guest's answer `errno`, and nothing reached
/// the backend.
fn assert_answered(run: &Run, errno: Errno, what: &str) {
    assert_not_issued(&run.injected, what);
    assert!(
        matches!(&run.result, Err(Error::Errno(got)) if *got == errno),
        "{what}: {:?}",
        run.result
    );
}

/// The flags Detcore records for the child are the flags of the call the
/// backend runs, whatever the guest's sibling stores into the struct once
/// Detcore has read it. A guest that asks for a child in a PID namespace of its
/// own, and a sibling that makes it a plain fork, must not leave Detcore with a
/// namespace init that the backend never made.
#[tokio::test]
async fn a_clone3_is_recorded_as_the_backend_runs_it() {
    let asked = clone_args(NEWPID, SIGCHLD, 0);
    for (what, stores) in [
        ("the flags", clone_args(0, SIGCHLD, 0)),
        (
            "the flags and the exit signal",
            clone_args(0, libc::SIGUSR1 as u64, 0),
        ),
        (
            "the flags and the child tid address",
            clone_args(libc::CLONE_THREAD as u64, SIGCHLD, 0x1000),
        ),
        ("everything", clone_args(u64::MAX >> 32, 63, u64::MAX)),
    ] {
        let run = Scenario::new(asked).sibling_stores(stores).run().await;
        let call = assert_ran(&run, &asked);
        assert_eq!(
            recorded(call),
            Some(NEWPID),
            "after a sibling's store of {what}"
        );
        assert_ne!(
            call.address, run.address,
            "the call runs from a copy of the struct, not from the guest's own"
        );
    }
}

/// Control for the test above: with no sibling the two agree, and the call
/// carries the guest's own bytes.
#[tokio::test]
async fn an_unrewritten_clone3_is_recorded_as_the_backend_runs_it() {
    let asked = clone_args(NEWPID, SIGCHLD, 0);
    let run = Scenario::new(asked).run().await;
    let call = assert_ran(&run, &asked);
    assert_eq!(recorded(call), Some(NEWPID));
}

/// `CLONE_UNTRACED` is cleared in the copy the backend runs, and only there:
/// Detcore records the call as the guest made it.
#[tokio::test]
async fn an_untraced_clone3_runs_without_the_flag_from_the_struct_read() {
    let asked = clone_args(UNTRACED | NEWPID, SIGCHLD, 0);
    let stores = clone_args(0, SIGCHLD, 0);
    let run = Scenario::new(asked).sibling_stores(stores).run().await;
    let call = assert_ran(&run, &clone_args(NEWPID, SIGCHLD, 0));
    assert_eq!(recorded(call), Some(UNTRACED | NEWPID));
    assert_ne!(call.address, run.address);
}

/// A backend whose scratch states a capacity below what the copies take (the
/// struct's takes 512 bytes, the array's 128 more; a push past a scratch's
/// capacity ends the run) is not asked for them, and the call does not run
/// from the guest's own struct or array in their place: the backend would read
/// those a second time, which is the race the copies close. It is refused by
/// name, with both sizes, and no task is created, whatever the call's flags.
#[tokio::test]
async fn a_clone3_the_backends_scratch_cannot_hold_is_refused_by_name_not_run() {
    let plain = clone_args(NEWPID, SIGCHLD, 0);
    let untraced = clone_args(UNTRACED, SIGCHLD, 0);
    let with_array = clone_args(0, SIGCHLD, 0);
    let array: &[libc::pid_t] = &[40_001];
    for (what, asked, entries, capacity, needed) in [
        ("a struct", plain, None, 100, 512),
        ("a struct, a byte short", plain, None, 511, 512),
        ("an untraced struct", untraced, None, 100, 512),
        ("a struct and an array", with_array, Some(array), 600, 640),
        (
            "a struct and an array, a byte short",
            with_array,
            Some(array),
            639,
            640,
        ),
    ] {
        let scenario = || {
            Scenario::new(asked)
                .scratch_capacity(capacity)
                .with_set_tid_if(entries)
        };
        let (injection, injected) = scenario().injection().await;
        let (errno, reason) = refusal(injection, &injected, what);
        assert_eq!(errno, Errno::ENOMEM, "{what}");
        assert!(
            reason.contains(&format!("capacity of {capacity} bytes"))
                && reason.contains(&format!("below the {needed} that the copies take")),
            "{what}: {reason}"
        );
        // Through the whole call: the guest gets the refusal a clone that
        // cannot be completed gets, and nothing ran.
        assert_answered(&scenario().run().await, Errno::ENOMEM, what);
    }
}

/// A scratch that states exactly what the copies take holds them: the call
/// runs from them.
#[tokio::test]
async fn a_clone3_the_scratch_holds_exactly_runs_from_the_copies() {
    let asked = clone_args(NEWPID, SIGCHLD, 0);
    let run = Scenario::new(asked).scratch_capacity(512).run().await;
    let call = assert_ran(&run, &asked);
    assert_ne!(call.address, run.address);

    let asked = clone_args(0, SIGCHLD, 0);
    let run = Scenario::new(asked)
        .with_set_tid(&[40_001])
        .scratch_capacity(640)
        .run()
        .await;
    assert_ran_from_copies(&run, &run.asked);
}

/// Where the copies cannot be written to the guest's stack, the call is
/// refused by name, and not run from the guest's own struct or array, whatever
/// its flags: that is a second read of them, by a backend whose sibling may
/// have rewritten them. A commit that failed has written the copies by then
/// (the double's does, as a backend's may), and the guest's own bytes are put
/// back over them.
#[tokio::test]
async fn a_clone3_whose_copies_cannot_be_written_is_refused_by_name_not_run() {
    const FILL: u8 = 0xa5;
    let array: &[libc::pid_t] = &[40_001];
    // Through the handler, a clean namespace struct also borrows the
    // stack once for the clone gate's capget, whose commit fails here
    // too, so the gate defers to the backend.
    for (what, asked, entries, handler_counts) in [
        ("a struct", clone_args(NEWPID, SIGCHLD, 0), None, (2, 2, 0)),
        (
            "an untraced struct",
            clone_args(UNTRACED, SIGCHLD, 0),
            None,
            (1, 1, 0),
        ),
        (
            "a struct and an array",
            clone_args(0, SIGCHLD, 0),
            Some(array),
            (1, 1, 0),
        ),
    ] {
        let scenario = || {
            Scenario::new(asked)
                .scratch_filled(FILL)
                .scratch_commit(Err(Errno::EFAULT))
                .with_set_tid_if(entries)
        };
        let injection = scenario().inject().await;
        // The scratch was taken, the commit to it was tried and failed after it
        // had written the copies, the guest's own bytes were put back over them,
        // and nothing reached the backend.
        assert!(
            injection.scratch.iter().all(|byte| *byte == FILL),
            "{what}: the guest's bytes were not put back after the commit failed"
        );
        let counts = (
            injection.checkouts,
            injection.commit_attempts,
            injection.commits,
        );
        let outcome = injection.outcome.expect("the run goes on");
        let (errno, reason) = refusal(outcome, &injection.injected, what);
        assert_eq!(errno, Errno::ENOMEM, "{what}");
        assert!(reason.contains(NOT_WRITABLE), "{what}: {reason}");
        assert_eq!(counts, (1, 1, 0), "{what}: taken, tried, and not made");
        let run = scenario().run().await;
        assert_answered(&run, Errno::ENOMEM, what);
        assert_eq!(
            (run.checkouts, run.commit_attempts, run.commits),
            handler_counts,
            "{what}: taken, tried, and not made, through the handler"
        );
    }
}

/// Where the guest's stack below its stack pointer cannot be read, so that the
/// bytes under the copies cannot be saved, nothing is staged and the call is
/// refused by name, not run from the guest's own struct or array.
#[tokio::test]
async fn a_clone3_whose_stack_below_cannot_be_read_is_refused_by_name_not_run() {
    let readable = libc::PROT_READ | libc::PROT_WRITE;
    let array: &[libc::pid_t] = &[40_001];
    for (what, protections, above, entries) in [
        (
            "the struct's copy",
            [libc::PROT_NONE, readable],
            RED_ZONE,
            None,
        ),
        (
            "the struct's copy, below an array's",
            [libc::PROT_NONE, readable],
            RED_ZONE + ARRAY_COPY,
            Some(array),
        ),
        (
            "the array's copy",
            [readable, libc::PROT_NONE],
            RED_ZONE + ARRAY_COPY,
            Some(array),
        ),
    ] {
        let scenario = || {
            Scenario::new(clone_args(0, SIGCHLD, 0))
                .stack_in_pages(protections, above)
                .with_set_tid_if(entries)
        };
        let (injection, injected) = scenario().injection().await;
        let (errno, reason) = refusal(injection, &injected, what);
        assert_eq!(errno, Errno::ENOMEM, "{what}");
        assert!(reason.contains(NOT_READABLE), "{what}: {reason}");
        assert_answered(&scenario().run().await, Errno::ENOMEM, what);
    }
}

/// The copies are staged below the stack pointer, where the kernel would write
/// through a pointer of the struct that leads there and the restore of the
/// bytes under the copies would undo it. Such a call is refused by name, and
/// not run from the guest's own struct, where its flags make the kernel use
/// the pointer (`CLONE_PIDFD` for pidfd, `CLONE_CHILD_SETTID` or
/// `CLONE_CHILD_CLEARTID` for child_tid, `CLONE_PARENT_SETTID` for
/// parent_tid); a pointer that its flags do not use is not checked
/// ([`a_clone3_pointer_that_its_flags_do_not_use_is_not_checked`]). The copies
/// are those that are staged: the struct's, and with an array the array's too.
#[tokio::test]
async fn a_clone3_with_a_pointer_into_the_copies_is_refused_by_name_not_run() {
    // What each case says: the field of the struct that holds the pointer, the
    // bytes between the pointer and the stack pointer, whether the call has an
    // array, and whether the pointer leads into the copies, which lie from
    // 640 bytes (768 with an array) to 128 bytes below the stack pointer. The
    // kernel writes four bytes through each of the pointers.
    for (what, field, below, array, into_copies) in [
        (
            "child_tid, in the struct's copy",
            CHILD_TID,
            200,
            false,
            true,
        ),
        (
            "parent_tid, in the struct's copy",
            PARENT_TID,
            200,
            false,
            true,
        ),
        ("pidfd, in the struct's copy", PIDFD, 200, false, true),
        (
            "child_tid, three of its bytes in the copies",
            CHILD_TID,
            131,
            false,
            true,
        ),
        (
            "child_tid, just above the copies",
            CHILD_TID,
            128,
            false,
            false,
        ),
        (
            "child_tid, one of its bytes in the copies",
            CHILD_TID,
            643,
            false,
            true,
        ),
        (
            "child_tid, just below the copies",
            CHILD_TID,
            644,
            false,
            false,
        ),
        ("child_tid, in the array's copy", CHILD_TID, 200, true, true),
        (
            "child_tid, below the copies of a struct alone",
            CHILD_TID,
            700,
            false,
            false,
        ),
        (
            "child_tid, in the copies of a struct and an array",
            CHILD_TID,
            700,
            true,
            true,
        ),
        (
            "child_tid, just below the copies of a struct and an array",
            CHILD_TID,
            772,
            true,
            false,
        ),
    ] {
        let scenario = || {
            let scratch = Box::new([0_u8; 4096]);
            let pointer = (arena_rsp(&scratch) - below) as u64;
            let asked = with_pointer(clone_args(0, SIGCHLD, 0), field, pointer);
            let scenario = Scenario::new(asked).scratch(scratch);
            if array {
                scenario.with_set_tid(&[40_001])
            } else {
                scenario
            }
        };
        let (injection, injected) = scenario().injection().await;
        if into_copies {
            let (errno, reason) = refusal(injection, &injected, what);
            assert_eq!(errno, Errno::ENOMEM, "{what}");
            assert!(reason.contains(POINTER_INTO_COPIES), "{what}: {reason}");
            assert_answered(&scenario().run().await, Errno::ENOMEM, what);
        } else {
            issued(&injection, &injected, what);
            let run = scenario().run().await;
            let call = assert_one_call(&run);
            assert_ne!(call.address, run.address, "{what}: the guest's own struct");
        }
    }
}

/// A stack pointer so low that the copies would be staged below address zero
/// has nowhere to stage them: the call is refused by name, and not run from
/// the guest's own struct.
#[tokio::test]
async fn a_clone3_whose_stack_pointer_is_too_low_is_refused_by_name_not_run() {
    let array: &[libc::pid_t] = &[40_001];
    for (what, rsp, entries) in [
        ("a stack pointer of zero", 0, None),
        ("a stack pointer of 500", 500, None),
        (
            "a stack pointer a byte short of room for a struct",
            RED_ZONE + STRUCT_COPY - 1,
            None,
        ),
        (
            "a stack pointer a byte short of room for a struct and an array",
            RED_ZONE + STRUCT_COPY + ARRAY_COPY - 1,
            Some(array),
        ),
    ] {
        let scenario = || {
            Scenario::new(clone_args(0, SIGCHLD, 0))
                .host_maps()
                .stack_pointer(rsp)
                .with_set_tid_if(entries)
        };
        let (injection, injected) = scenario().injection().await;
        let (errno, reason) = refusal(injection, &injected, what);
        assert_eq!(errno, Errno::ENOMEM, "{what}");
        assert!(reason.contains(STACK_TOO_LOW), "{what}: {reason}");
        assert_answered(&scenario().run().await, Errno::ENOMEM, what);
    }
}

/// A struct with a nonzero byte past the 512 that Detcore stages is answered
/// E2BIG, as Linux answers it: `copy_struct_from_user` fails a nonzero byte
/// past the 88 bytes of the kernel's struct with E2BIG, as the first check after
/// the two on the size. The call is not run from the guest's own struct, which
/// it would take the staging to leave unread. Up to 512 bytes, and for a tail
/// of zeros, the call is staged: the kernel judges the copy as it would the
/// struct.
#[tokio::test]
async fn a_clone3_with_nonzero_bytes_past_the_staged_maximum_is_answered_e2big_not_run() {
    // The struct's size, the place of its nonzero byte past the 88 that the
    // kernel knows, and the size of the copy the backend is asked to run,
    // where there is one.
    for (what, size, nonzero_at, staged) in [
        ("a byte at 599 of 600", 600, Some(599), None),
        ("a byte at 512 of 513", 513, Some(512), None),
        ("a byte at 4095 of 4096", 4096, Some(4095), None),
        ("a byte at 600 of 4096", 4096, Some(600), None),
        ("a byte at 511 of 512", 512, Some(511), Some(512)),
        ("a byte at 88 of 600", 600, Some(88), Some(89)),
        ("only zeros past the struct, of 600", 600, None, Some(88)),
        ("only zeros past the struct, of 4096", 4096, None, Some(88)),
    ] {
        let scenario = || Scenario::new(clone_args(0, SIGCHLD, 0)).longer(size, nonzero_at);
        let (injection, injected) = scenario().injection().await;
        match staged {
            None => {
                assert_eq!(answer(injection, &injected, what), Errno::E2BIG, "{what}");
                assert_answered(&scenario().run().await, Errno::E2BIG, what);
                // In a run where Detcore chooses the IDs the plan for such a
                // struct is to issue it as made, which no call is.
                assert_answered(&scenario().chosen_ids().run().await, Errno::E2BIG, what);
            }
            Some(staged) => {
                issued(&injection, &injected, what);
                let run = scenario().run().await;
                let call = assert_one_call(&run);
                assert_eq!(call.size, staged, "{what}");
                assert_eq!(call.bytes.len(), staged, "{what}");
                assert_eq!(call.bytes[..ARGS_SIZE], run.asked, "{what}");
                if let Some(at) = nonzero_at {
                    assert_eq!(call.bytes[at], 0xff, "{what}");
                }
                assert_ne!(call.address, run.address, "{what}: the guest's own struct");
            }
        }
    }
}

/// A struct that every kernel fails before it creates anything gets Linux's
/// answer, decided from the one read, in the kernel's own order
/// (`copy_clone_args_from_user`: E2BIG over a page, EINVAL under the first
/// version, then the read, whose fault is EFAULT). The call is not run, so
/// the backend does not read the guest's struct a second time, in a run that
/// chooses the guest's IDs too.
#[tokio::test]
async fn a_clone3_struct_every_kernel_refuses_is_answered_with_linuxs_errno_not_run() {
    const IN_THE_KERNELS_HALF: usize = 0xffff_8000_0000_0000;
    let asked = clone_args(NEWPID, SIGCHLD, 0);
    // What the call names: a size, and an address if it is not the guest's own.
    for (what, size, address, errno) in [
        ("a size under the first version", 32, None, Errno::EINVAL),
        ("a byte under the first version", 63, None, Errno::EINVAL),
        ("a size over a page", 8192, None, Errno::E2BIG),
        ("a byte over a page", 4097, None, Errno::E2BIG),
        (
            "a size under the first version, at an address that faults",
            32,
            Some(IN_THE_KERNELS_HALF),
            Errno::EINVAL,
        ),
        (
            "a size over a page, at an address that faults",
            8192,
            Some(IN_THE_KERNELS_HALF),
            Errno::E2BIG,
        ),
        (
            "an address that faults",
            ARGS_SIZE,
            Some(IN_THE_KERNELS_HALF),
            Errno::EFAULT,
        ),
        (
            "the first version's size, at an address that faults",
            64,
            Some(IN_THE_KERNELS_HALF),
            Errno::EFAULT,
        ),
    ] {
        let scenario = || {
            let scenario = Scenario::new(asked).names_size(size);
            match address {
                Some(address) => scenario.names_address(address),
                None => scenario,
            }
        };
        let (injection, injected) = scenario().injection().await;
        assert_eq!(answer(injection, &injected, what), errno, "{what}");
        assert_answered(&scenario().run().await, errno, what);
        // In a run where Detcore chooses the IDs the call is planned too (a
        // struct every kernel refuses gets the plan that leaves it to the
        // kernel), and is answered all the same, from the one read.
        assert_answered(&scenario().chosen_ids().run().await, errno, what);
    }
}

/// A struct that Detcore cannot read with the guest's own access, which the
/// kernel may still read, cannot be recorded or checked from one read of it.
/// The call is refused by name, with EFAULT for a run that allows unsupported
/// operations, and not run from the guest's own struct, which the backend would
/// read a second time.
#[tokio::test]
async fn a_clone3_struct_that_cannot_be_read_is_refused_by_name_not_run() {
    // A page that no mapping of this process holds, and the sizes of a struct
    // that does and does not reach the `set_tid` fields.
    const UNMAPPED: usize = 0x1000;
    for (what, size) in [
        ("a struct of 64 bytes", 64),
        ("a struct of 72 bytes", 72),
        ("a struct of 88 bytes", ARGS_SIZE),
    ] {
        let scenario = || {
            Scenario::new(clone_args(0, SIGCHLD, 0))
                .names_address(UNMAPPED)
                .names_size(size)
        };
        let (injection, injected) = scenario().injection().await;
        let (errno, reason) = refusal(injection, &injected, what);
        assert_eq!(errno, Errno::EFAULT, "{what}");
        assert!(
            reason.contains("cannot be read with the guest's own access"),
            "{what}: {reason}"
        );
        assert_answered(&scenario().run().await, Errno::EFAULT, what);
        // In a run where Detcore chooses the IDs a struct long enough to name
        // a `set_tid` is refused before it is planned, as above. A shorter one
        // has unknown flags too, so it counts as untraced, which the plan
        // refuses by ending the run, by name. Nothing is issued, from the
        // guest's own struct or any.
        if size > SET_TID_SIZE {
            assert_answered(&scenario().chosen_ids().run().await, Errno::EFAULT, what);
        } else {
            let (reason, injected) = scenario().chosen_ids().run_ending_by_policy().await;
            assert_not_issued(&injected, what);
            assert!(
                reason.contains("could not read its struct clone_args"),
                "{what}: {reason}"
            );
        }
    }
}

/// A `clone3` that reaches the injection with no read of its arguments, which
/// the handler always makes, is refused by name: there is nothing to issue it
/// from but the guest's own struct.
#[tokio::test]
async fn a_clone3_reaching_injection_without_a_read_is_refused_by_name_not_run() {
    let (injection, injected) = Scenario::new(clone_args(0, SIGCHLD, 0))
        .injection_without_a_read()
        .await;
    let (errno, reason) = refusal(injection, &injected, "no read");
    assert_eq!(errno, Errno::ENOMEM);
    assert!(
        reason.contains("without a read of its arguments"),
        "{reason}"
    );
}

/// The `set_tid` entry that the reused-id refusal checks against the run's
/// earlier tasks is the entry the backend runs, whatever the guest's sibling
/// stores into the array once Detcore has read it. An id the check never saw
/// must not reach the kernel: Detcore keeps per-task state by that id, and a
/// new task given an earlier task's id took over its state
/// (https://github.com/rrnewton/hermit/issues/4370).
#[tokio::test]
async fn a_set_tid_array_is_run_as_it_was_checked() {
    const CHECKED: libc::pid_t = 40_001;
    const REWRITTEN: libc::pid_t = 40_002;
    let asked = clone_args(0, SIGCHLD, 0);
    let run = Scenario::new(asked)
        .with_set_tid(&[CHECKED])
        .sibling_tids(&[REWRITTEN])
        .run()
        .await;
    let call = assert_one_call(&run);
    assert_eq!(
        run.checked_ids,
        [CHECKED],
        "Detcore checks the entry of the array it read"
    );
    let (_, entries) = call.set_tid.as_ref().expect("the backend read an array");
    assert_eq!(
        entries,
        &[CHECKED],
        "Detcore checked set_tid entry {CHECKED}, but the backend ran set_tid {entries:?}"
    );
    assert_ran_from_copies(&run, &run.asked);
}

/// Control for the test above: with no sibling the backend runs the array
/// Detcore checked, whatever it is made of.
#[tokio::test]
async fn an_unrewritten_set_tid_array_is_run_as_it_was_checked() {
    let asked = clone_args(0, SIGCHLD, 0);
    let run = Scenario::new(asked)
        .with_set_tid(&[40_001, 40_002, 40_003])
        .run()
        .await;
    let call = assert_one_call(&run);
    assert_eq!(
        run.checked_ids,
        [40_001],
        "the entry for Hermit's namespace"
    );
    let (_, entries) = call.set_tid.as_ref().expect("the backend read an array");
    assert_eq!(entries, &[40_001, 40_002, 40_003]);
}

/// With `CLONE_NEWPID` the first entry names the task in the new namespace
/// and the second its id in Hermit's, which is the one checked.
#[tokio::test]
async fn a_set_tid_array_for_a_new_pid_namespace_checks_its_second_entry() {
    const IN_NEW_NAMESPACE: libc::pid_t = 1;
    const IN_HERMITS: libc::pid_t = 40_005;
    const REWRITTEN: libc::pid_t = 40_006;
    let asked = clone_args(NEWPID, SIGCHLD, 0);
    let run = Scenario::new(asked)
        .with_set_tid(&[IN_NEW_NAMESPACE, IN_HERMITS])
        .sibling_tids(&[IN_NEW_NAMESPACE, REWRITTEN])
        .run()
        .await;
    let call = assert_one_call(&run);
    assert_eq!(run.checked_ids, [IN_HERMITS]);
    let (_, entries) = call.set_tid.as_ref().expect("the backend read an array");
    assert_eq!(
        entries,
        &[IN_NEW_NAMESPACE, IN_HERMITS],
        "Detcore checked set_tid entry {IN_HERMITS}, but the backend ran set_tid {entries:?}"
    );
}

/// `CLONE_UNTRACED` and a `set_tid` array together: the copy clears the flag
/// and names the array Detcore read.
#[tokio::test]
async fn an_untraced_clone3_with_a_set_tid_array_runs_the_array_it_checked() {
    const CHECKED: libc::pid_t = 40_001;
    let asked = clone_args(UNTRACED, SIGCHLD, 0);
    let run = Scenario::new(asked)
        .with_set_tid(&[CHECKED])
        .sibling_tids(&[40_002])
        .run()
        .await;
    let call = assert_one_call(&run);
    assert_eq!(flags_of(&call.bytes), 0, "the flag is cleared in the copy");
    assert_eq!(recorded(call), Some(UNTRACED));
    let (_, entries) = call.set_tid.as_ref().expect("the backend read an array");
    assert_eq!(entries, &[CHECKED]);
}

/// What `plan_clone_id` can decide for a `clone3`, one plan each (a struct
/// every kernel refuses is answered before it is planned).
fn every_plan(asked: &[u8; ARGS_SIZE]) -> Vec<(&'static str, ClonePlan)> {
    vec![
        ("the kernel numbers the task", ClonePlan::Kernel),
        ("the guest chooses its task's ids", ClonePlan::GuestChosen),
        (
            "as made, for a host id",
            ClonePlan::AsMade {
                reason: "a test".to_owned(),
            },
        ),
        ("a call every kernel refuses", ClonePlan::KernelRefuses),
        (
            "a chosen id, with no sealed input to issue it from",
            ClonePlan::Chosen(ChosenId::for_test(*asked, ARGS_SIZE, 5001)),
        ),
    ]
}

/// Whatever its plan, a `clone3` is issued from the staged copy of the struct
/// Detcore read, never from the guest's own: the call a plan makes, the
/// guest's own call that a chosen-ID plan falls back to when it cannot be
/// given its ID, and the call a host ID is reported for. A sibling's store
/// into the guest's struct, after Detcore read it, reaches none of them, and
/// the copy was staged for each.
#[tokio::test]
async fn every_plan_issues_the_clone3_from_the_staged_copy() {
    const CHECKED: libc::pid_t = 40_001;
    const REWRITTEN: libc::pid_t = 40_002;
    let asked = clone_args(NEWPID, SIGCHLD, 0);
    let stores = clone_args(0, libc::SIGUSR1 as u64, 0x1000);
    for with_array in [false, true] {
        for (what, plan) in every_plan(&asked) {
            let scenario = Scenario::new(asked).sibling_stores(stores).plan(plan);
            let injection = if with_array {
                // The array too: a sibling rewrites the guest's own.
                scenario
                    .with_set_tid(&[CHECKED])
                    .sibling_tids(&[REWRITTEN])
                    .inject()
                    .await
            } else {
                scenario.inject().await
            };
            let what = format!("{what}{}", if with_array { ", with an array" } else { "" });
            let outcome = injection.outcome.as_ref().expect("the run goes on");
            let call = issued(outcome, &injection.injected, &what);
            assert_ne!(
                call.address, injection.address,
                "{what}: the call was issued from the guest's own struct"
            );
            assert_eq!(injection.commits, 1, "{what}: the copy was staged, once");
            if with_array {
                let (address, entries) = call.set_tid.as_ref().expect("the call names an array");
                assert_ne!(
                    *address, injection.tids_address,
                    "{what}: the call was issued with the guest's own array"
                );
                assert_eq!(
                    entries,
                    &[CHECKED],
                    "{what}: the backend ran what a sibling stored since Detcore read the array"
                );
                assert_eq!(call.bytes[..SET_TID], asked[..SET_TID], "{what}");
                assert_eq!(word_at(&call.bytes, SET_TID_SIZE), 1, "{what}");
                assert_eq!(
                    call.bytes[SET_TID_SIZE + 8..],
                    asked[SET_TID_SIZE + 8..],
                    "{what}"
                );
            } else {
                assert_eq!(
                    call.bytes,
                    asked.to_vec(),
                    "{what}: the backend ran what a sibling stored since Detcore read the struct"
                );
            }
        }
    }
}

/// A call made as made, whose task has a host ID, is issued from the copy
/// when it is a `CLONE_VFORK` call (reported before it is issued) and when it
/// creates a task (reported after), as for any other.
#[tokio::test]
async fn an_as_made_clone3_is_issued_from_the_staged_copy_when_it_creates_a_task() {
    let stores = clone_args(0, libc::SIGUSR1 as u64, 0x1000);
    let vfork = (libc::CLONE_VFORK | libc::CLONE_VM) as u64;
    for (what, asked, result) in [
        (
            "a vfork that fails",
            with_child_stack(clone_args(vfork, SIGCHLD, 0), CHILD_STACK, CHILD_STACK_SIZE),
            Err(Errno::EAGAIN),
        ),
        (
            "a vfork that creates a task",
            with_child_stack(clone_args(vfork, SIGCHLD, 0), CHILD_STACK, CHILD_STACK_SIZE),
            Ok(4242),
        ),
        (
            "a call that creates a task",
            clone_args(NEWPID, SIGCHLD, 0),
            Ok(4242),
        ),
    ] {
        let injection = Scenario::new(asked)
            .sibling_stores(stores)
            .plan(ClonePlan::AsMade {
                reason: "a test".to_owned(),
            })
            .backend_result(result)
            .inject()
            .await;
        assert!(
            matches!(&injection.outcome, Some(CloneInjection::Ran(got)) if *got == result),
            "{what}: {:?}",
            injection.outcome
        );
        let [call] = injection.injected.as_slice() else {
            panic!(
                "{what}: the backend received {} calls",
                injection.injected.len()
            );
        };
        assert_eq!(call.bytes, asked.to_vec(), "{what}");
        assert_ne!(call.address, injection.address, "{what}");
        assert_eq!(injection.commits, 1, "{what}");
    }
}

/// In a run that chooses the guest's IDs the real handler plans the call
/// (`plan_clone_id`), whose plan for it here issues it as made, and a sibling
/// stores into the guest's struct once Detcore has read it. The backend is not
/// asked to read the guest's own struct a second time.
#[tokio::test]
async fn a_chosen_id_run_issues_the_clone3_from_the_staged_copy() {
    let asked = clone_args(NEWPID, SIGCHLD, 0);
    let stores = clone_args(0, libc::SIGUSR1 as u64, 0x1000);
    let run = Scenario::new(asked)
        .sibling_stores(stores)
        .chosen_ids()
        .run()
        .await;
    let call = assert_ran(&run, &asked);
    assert_eq!(recorded(call), Some(NEWPID));
    assert_ne!(call.address, run.address, "the guest's own struct");
}

/// The guest's stack is as it was found after the call: what the copies were
/// staged over is put back, whatever the plan and the call's result.
#[tokio::test]
async fn a_staged_clone3_puts_back_the_bytes_under_its_copies() {
    const FILL: u8 = 0xa5;
    let asked = clone_args(NEWPID, SIGCHLD, 0);
    let array: &[libc::pid_t] = &[40_001];
    for (what, plan, entries, result) in [
        ("a struct", ClonePlan::Kernel, None, Err(Errno::EAGAIN)),
        (
            "a struct and an array",
            ClonePlan::Kernel,
            Some(array),
            Err(Errno::EAGAIN),
        ),
        (
            "a task made as made",
            ClonePlan::AsMade {
                reason: "a test".to_owned(),
            },
            None,
            Ok(4242),
        ),
        (
            "a chosen id's fallback",
            ClonePlan::Chosen(ChosenId::for_test(asked, ARGS_SIZE, 5001)),
            None,
            Err(Errno::EAGAIN),
        ),
    ] {
        let injection = Scenario::new(asked)
            .scratch_filled(FILL)
            .with_set_tid_if(entries)
            .plan(plan)
            .backend_result(result)
            .inject()
            .await;
        assert!(injection.outcome.is_some(), "{what}");
        assert_eq!(injection.commits, 1, "{what}: the copies were staged");
        let left = injection
            .scratch
            .iter()
            .filter(|byte| **byte != FILL)
            .count();
        assert_eq!(
            left, 0,
            "{what}: {left} bytes of the guest's stack were left as staged"
        );
    }
}

/// What the kernel stores through the struct's pointers, which lie beside the
/// copies, when the call creates a task, is there after the call: the restore
/// of the bytes under the copies reaches no further than the copies do, and
/// puts back all of them, so that the stores are the only bytes of the
/// scratch that are not what the guest's stack held.
#[tokio::test]
async fn a_kernels_stores_beside_the_copies_survive_the_restore() {
    const VALUE: u32 = 0x1234_5678;
    const FILL: u8 = 0xa5;
    let array: &[libc::pid_t] = &[40_001];
    // How far below the stack pointer each of the three pointers (pidfd,
    // child_tid, parent_tid) leads, and whether the call has an array. The
    // copies lie from 640 bytes (768 with an array) to 128 bytes below it.
    for (what, below, entries) in [
        ("above the copies of a struct", [128, 124, 120], None),
        ("below the copies of a struct", [644, 648, 652], None),
        (
            "above the copies of a struct and an array",
            [128, 124, 120],
            Some(array),
        ),
        (
            "below the copies of a struct and an array",
            [772, 776, 780],
            Some(array),
        ),
    ] {
        let scratch = Box::new([FILL; 4096]);
        let (base, rsp) = (scratch.as_ptr() as usize, arena_rsp(&scratch));
        let asked = [PIDFD, CHILD_TID, PARENT_TID]
            .into_iter()
            .zip(below)
            .fold(clone_args(0, SIGCHLD, 0), |asked, (field, below)| {
                with_pointer(asked, field, (rsp - below) as u64)
            });
        let injection = Scenario::new(asked)
            .scratch(scratch)
            .with_set_tid_if(entries)
            .backend_result(Ok(4242))
            .kernel_writes(VALUE)
            .inject()
            .await;
        let outcome = injection.outcome.as_ref().expect("the run goes on");
        created(outcome, &injection.injected, what);
        assert_eq!(injection.commits, 1, "{what}: the copies were staged");
        let stores: Vec<usize> = below.iter().map(|below| rsp - below - base).collect();
        for (store, below) in stores.iter().zip(below) {
            assert_eq!(
                injection.scratch[*store..store + 4],
                VALUE.to_ne_bytes(),
                "{what}: the kernel's store {below} bytes below the stack pointer"
            );
        }
        // Every other byte is what the guest's stack held, the copies'
        // included, which were staged over it and put back.
        for (at, byte) in injection.scratch.iter().enumerate() {
            if stores.iter().any(|store| (*store..store + 4).contains(&at)) {
                continue;
            }
            assert_eq!(
                *byte, FILL,
                "{what}: byte {at} of the scratch is not what the guest's stack held"
            );
        }
    }
}

/// A pointer of the struct that leads to the copies through a second mapping
/// of the same shared memory, which its address alone does not show, is
/// refused by name as one that leads into them is: the kernel would write
/// through it, and the restore of the bytes under the copies would undo that
/// write. The guest's stack here is two pages of a memfd that is mapped twice,
/// and the pointers lead into the other mapping. A pointer that leads beside
/// the copies there is not refused, and the kernel's store through it is seen
/// after the restore.
#[tokio::test]
async fn a_clone3_pointer_to_the_copies_through_a_second_mapping_is_refused_by_name_not_run() {
    const VALUE: u32 = 0x1234_5678;
    const ABOVE: usize = 1500;
    let array: &[libc::pid_t] = &[40_001];
    // The field of the struct that holds the pointer, the bytes between the
    // pointer and the stack pointer, whether the call has an array, and
    // whether the pointer leads to the copies, which lie from 640 bytes (768
    // with an array) to 128 bytes below the stack pointer.
    for (what, field, below, entries, into_copies) in [
        (
            "child_tid, in the struct's copy",
            CHILD_TID,
            200,
            None,
            true,
        ),
        (
            "parent_tid, in the struct's copy",
            PARENT_TID,
            200,
            None,
            true,
        ),
        ("pidfd, in the struct's copy", PIDFD, 200, None, true),
        (
            "child_tid, three of its bytes in the copies",
            CHILD_TID,
            131,
            None,
            true,
        ),
        (
            "child_tid, one of its bytes in the copies",
            CHILD_TID,
            643,
            None,
            true,
        ),
        (
            "child_tid, in the array's copy",
            CHILD_TID,
            200,
            Some(array),
            true,
        ),
        (
            "child_tid, just above the copies",
            CHILD_TID,
            128,
            None,
            false,
        ),
        (
            "child_tid, just below the copies",
            CHILD_TID,
            644,
            None,
            false,
        ),
        (
            "child_tid, just below the copies of a struct and an array",
            CHILD_TID,
            772,
            Some(array),
            false,
        ),
    ] {
        let scenario = || {
            let pages = Pages::shared();
            let rsp = pages.base + PAGE + ABOVE;
            let pointer = pages.in_twin(rsp - below) as u64;
            let asked = with_pointer(clone_args(0, SIGCHLD, 0), field, pointer);
            Scenario::new(asked)
                .host_maps()
                .with_set_tid_if(entries)
                .stack_in_shared_pages(pages, ABOVE)
        };
        if into_copies {
            let injection = scenario().inject().await;
            let (checkouts, commits) = (injection.checkouts, injection.commits);
            let outcome = injection.outcome.expect("the run goes on");
            let (errno, reason) = refusal(outcome, &injection.injected, what);
            assert_eq!(errno, Errno::ENOMEM, "{what}");
            assert!(reason.contains(SECOND_MAPPING), "{what}: {reason}");
            // The scratch was asked for, and nothing was written to the stack.
            assert_eq!((checkouts, commits), (1, 0), "{what}");
        } else {
            let injection = scenario()
                .backend_result(Ok(4242))
                .kernel_writes(VALUE)
                .inject()
                .await;
            let outcome = injection.outcome.as_ref().expect("the run goes on");
            created(outcome, &injection.injected, what);
            assert_eq!(injection.commits, 1, "{what}");
            // The kernel's store through the twin is seen through the stack's
            // mapping, and the restore left it be.
            let StackAt::Pages(pages, _) = &injection.stack_at else {
                unreachable!("the stack is its pages")
            };
            let mut stored = [0_u8; 4];
            let seen = Addr::<u8>::from_raw(pages.base + PAGE + ABOVE - below).unwrap();
            LocalMemory::new().read_exact(seen, &mut stored).unwrap();
            assert_eq!(
                stored,
                VALUE.to_ne_bytes(),
                "{what}: the kernel's store through the other mapping"
            );
        }
    }
}

/// Controls for the test above: the stack is memory that the copies do not
/// share with anything a pointer reaches. A private stack that is a private
/// mapping of the file the pointer's pages are a shared mapping of, and a
/// shared stack whose pointers lead into another file's pages, are staged as
/// any other, and the kernel's store through the pointer is there after the
/// call.
#[tokio::test]
async fn a_clone3_whose_pointers_reach_no_mapping_of_the_copies_is_staged() {
    const VALUE: u32 = 0x1234_5678;
    const ABOVE: usize = 1500;
    // A private stack, a private mapping of the memfd that the pointer's pages
    // are a shared mapping of, at the same offsets: the same file, not the same
    // memory, since a private mapping's pages are its own once written.
    let pages = Pages::private_over_shared();
    let pointer = pages.in_twin(pages.base + PAGE + ABOVE - 200) as u64;
    let asked = with_pointer(clone_args(0, SIGCHLD, 0), CHILD_TID, pointer);
    let injection = Scenario::new(asked)
        .host_maps()
        .stack_in_shared_pages(pages, ABOVE)
        .backend_result(Ok(4242))
        .kernel_writes(VALUE)
        .inject()
        .await;
    let outcome = injection.outcome.as_ref().expect("the run goes on");
    created(outcome, &injection.injected, "a private stack");
    assert_eq!(injection.commits, 1);
    let mut stored = [0_u8; 4];
    let seen = Addr::<u8>::from_raw(pointer as usize).unwrap();
    // The pages are the guest's, which the injection keeps, so that the
    // kernel's store can be read after the call.
    assert!(matches!(injection.stack_at, StackAt::Pages(..)));
    LocalMemory::new().read_exact(seen, &mut stored).unwrap();
    assert_eq!(stored, VALUE.to_ne_bytes());

    // A shared stack and a pointer into pages of another memfd.
    let other = Pages::shared();
    let pointer = (other.base + PAGE + ABOVE - 200) as u64;
    let asked = with_pointer(clone_args(0, SIGCHLD, 0), CHILD_TID, pointer);
    let injection = Scenario::new(asked)
        .host_maps()
        .stack_in_shared_pages(Pages::shared(), ABOVE)
        .backend_result(Ok(4242))
        .kernel_writes(VALUE)
        .inject()
        .await;
    let outcome = injection.outcome.as_ref().expect("the run goes on");
    created(outcome, &injection.injected, "a shared stack");
    assert_eq!(injection.commits, 1);
    let mut stored = [0_u8; 4];
    let seen = Addr::<u8>::from_raw(pointer as usize).unwrap();
    LocalMemory::new().read_exact(seen, &mut stored).unwrap();
    assert_eq!(stored, VALUE.to_ne_bytes());
}

/// `/proc/<tid>/maps` lines of a process with one memfd mapped twice, shared (at
/// 0x7f0000000000 and 0x7f0000010000, offset 0), once more at a later offset
/// (0x7f0000030000, from 0x1000), and once privately (0x7f0000060000, offset
/// 0), beside an anonymous private mapping, another memfd and the same inode on
/// another device.
const MAPS: &str = "\
7f0000000000-7f0000002000 rw-s 00000000 00:01 4242       /memfd:clone3 (deleted)
7f0000010000-7f0000012000 rw-s 00000000 00:01 4242       /memfd:clone3 (deleted)
7f0000020000-7f0000022000 rw-p 00000000 00:00 0
7f0000030000-7f0000032000 rw-s 00001000 00:01 4242       /memfd:clone3 (deleted)
7f0000040000-7f0000042000 rw-s 00000000 00:01 4243       /memfd:other (deleted)
7f0000050000-7f0000052000 rw-s 00000000 00:02 4242       /elsewhere
7f0000060000-7f0000062000 rw-p 00000000 00:01 4242       /memfd:clone3 (deleted)
";

/// A pointee of four bytes at `address`, as a `clone3`'s `child_tid`.
fn child_tid_at(address: usize) -> [Pointee; 1] {
    [("child_tid", address, 4)]
}

/// Two mappings are one memory when both are shared and name the same file, on
/// the same device, over file offsets that meet.
#[test]
fn a_shared_mapping_of_the_same_file_offsets_is_an_alias() {
    let window = 0x7f0000000800..0x7f0000000a80;
    // The same offsets, 0x800 to 0xa80, in the other mapping of the file.
    for (what, pointee, alias) in [
        ("the same offset, in the twin", 0x7f0000010a00, true),
        ("a byte inside the window", 0x7f00000109ff, true),
        ("the first byte of the window", 0x7f0000010800, true),
        ("the last byte of the window", 0x7f0000010a7f, true),
        ("three bytes of the window", 0x7f0000010a7d, true),
        ("just past the window", 0x7f0000010a80, false),
        ("just before the window", 0x7f00000107fc, false),
        ("one byte of the window", 0x7f00000107fd, true),
        ("another page of the file", 0x7f0000011000, false),
        // 0x7f0000030000 is offset 0x1000 of the file: this is 0x1010.
        ("a mapping from a later offset", 0x7f0000030010, false),
        ("another file", 0x7f0000040a00, false),
        ("the same inode on another device", 0x7f0000050a00, false),
        ("a private mapping", 0x7f0000020a00, false),
        (
            "a private mapping of the same file at the same offset",
            0x7f0000060a00,
            false,
        ),
        ("no mapping", 0x7f0000070000, false),
    ] {
        let answer = mapping_alias(MAPS, &window, &child_tid_at(pointee));
        assert_eq!(answer.is_some(), alias, "{what}: {answer:?}");
        if let Some(clause) = answer {
            assert!(clause.contains(SECOND_MAPPING), "{what}: {clause}");
            assert!(clause.contains("child_tid"), "{what}: {clause}");
        }
    }

    // A window that lies from a later offset sees the later mapping's pointee.
    let later = 0x7f0000001000..0x7f0000001100;
    assert!(mapping_alias(MAPS, &later, &child_tid_at(0x7f0000030010)).is_some());
    assert!(mapping_alias(MAPS, &later, &child_tid_at(0x7f0000030100)).is_none());

    // A private window cannot be seen through another mapping, though that is
    // a mapping of the same file at the same offsets.
    let private = 0x7f0000020800..0x7f0000020a80;
    assert!(mapping_alias(MAPS, &private, &child_tid_at(0x7f0000010a00)).is_none());
    let private_of_the_file = 0x7f0000060800..0x7f0000060a80;
    assert!(mapping_alias(MAPS, &private_of_the_file, &child_tid_at(0x7f0000010a00)).is_none());
    // No window, no alias.
    assert!(mapping_alias("", &window, &child_tid_at(0x7f0000010a00)).is_none());
    // A pointee that takes no bytes reaches nothing.
    assert!(mapping_alias(MAPS, &window, &[("set_tid", 0x7f0000010a00, 0)]).is_none());
    // The pointee that aliases is the one named, among others that do not.
    let pointees = [
        ("pidfd", 0x7f0000011000, 4),
        ("parent_tid", 0x7f0000010a00, 4),
        ("child_tid", 0x7f0000040a00, 4),
    ];
    let clause = mapping_alias(MAPS, &window, &pointees).expect("parent_tid aliases");
    assert!(clause.contains("parent_tid"), "{clause}");
    // A pointee that starts in no mapping and ends in the twin is judged by the part that lies over the file.
    let spread = [("set_tid", 0x7f0000011ff0, 0x2000_usize)];
    assert!(mapping_alias(MAPS, &(0x7f0000000000..0x7f0000000010), &spread).is_none());
    let spread = [("set_tid", 0x7f000000fff0, 0x40_usize)];
    assert!(mapping_alias(MAPS, &(0x7f0000000000..0x7f0000000010), &spread).is_some());
}

/// A line of the mappings that does not parse leaves open what it maps, which
/// may be the copies' second mapping: refused, by name.
#[test]
fn a_mapping_line_that_does_not_parse_is_refused() {
    let window = 0x7f0000000800..0x7f0000000a80;
    for line in [
        "garbage",
        "7f0000010000-7f0000012000 rw-s",
        "7f0000010000 rw-s 00000000 00:01 4242",
        "7f0000010000-7f0000012000 rw-s zz 00:01 4242",
        "7f0000010000-7f0000012000 rw-s 00000000 00:01 inode",
    ] {
        let maps = format!("{MAPS}{line}\n");
        let clause = mapping_alias(&maps, &window, &child_tid_at(0x7f0000011000));
        assert!(
            clause
                .as_deref()
                .is_some_and(|clause| clause.contains("cannot be parsed")),
            "{line}: {clause:?}"
        );
    }
}

/// Where the mappings cannot be read at all, a pointer that leads to the
/// copies through a second mapping cannot be ruled out: refused, by name.
#[test]
fn mappings_that_cannot_be_read_leave_the_alias_question_open() {
    // No task has this id: the kernel's pid_max is far below it.
    let clause =
        alias_of_copies(i32::MAX - 1, &(0x1000..0x2000), &child_tid_at(0x3000)).expect("refused");
    assert!(clause.contains("mappings cannot be read"), "{clause}");
    // This process's mappings can be read, and show no alias of anything here.
    assert!(
        alias_of_copies(
            std::process::id() as i32,
            &(0x1000..0x2000),
            &child_tid_at(0x3000)
        )
        .is_none()
    );
}

/// What the reason of a refusal for a changed copy says of when it changed.
const WHILE_THE_CALL_RAN: &str = "while the call ran";

/// A call that ran, and was refused by name afterwards: the one call the
/// backend received, the errno the guest gets, and the reason.
fn refused_after_running(injection: Injection, what: &str) -> (Errno, String) {
    assert_eq!(
        injection.injected.len(),
        1,
        "{what}: the backend received {} calls",
        injection.injected.len()
    );
    assert!(injection.policy_refusal.is_none(), "{what}");
    match injection.outcome {
        Some(CloneInjection::Refused { errno, reason }) => (errno, reason),
        other => panic!("{what}: not refused by name: {other:?}"),
    }
}

/// A store into the copies, or an unmapping of the page they lie in, while a
/// vfork that then fails runs (a vfork is the call that is read back, as a check
/// on the scheduler's barrier) may have changed what the backend read: the call
/// is refused by name, not answered with the failure it gave.
#[tokio::test]
async fn a_copy_changed_while_a_failed_clone3_ran_is_refused_by_name() {
    let asked = vfork_on_a_stack_of_its_own();
    let readable = libc::PROT_READ | libc::PROT_WRITE;
    let array: &[libc::pid_t] = &[40_001];
    // What the sibling does, what the refusal says changed, and the failure
    // the call gave, which the guest does not get: the backend's own EAGAIN, or
    // the EFAULT of a read of a page that was made inaccessible first.
    for (what, entries, tamper, changed, failure) in [
        (
            "the struct's flags",
            None,
            Tamper::Struct(0, 0_u64.to_ne_bytes().to_vec()),
            "its copy of the struct changed",
            "EAGAIN",
        ),
        (
            "the struct's exit signal",
            None,
            Tamper::Struct(32, (libc::SIGUSR1 as u64).to_ne_bytes().to_vec()),
            "its copy of the struct changed",
            "EAGAIN",
        ),
        (
            "an entry of the array",
            Some(array),
            Tamper::ArrayEntry(0, 40_002),
            "its copy of the set_tid array changed",
            "EAGAIN",
        ),
        (
            "the page of the struct's copy, made inaccessible before the read",
            None,
            Tamper::Unmap,
            "its copy of the struct cannot be read back",
            "EFAULT",
        ),
        (
            "the page of the copies of a struct and an array, made inaccessible",
            Some(array),
            Tamper::Unmap,
            "its copy of the struct cannot be read back",
            "EFAULT",
        ),
        (
            "the page of the struct's copy, made inaccessible after the read",
            None,
            Tamper::UnmapAfterRead,
            "its copy of the struct cannot be read back",
            "EAGAIN",
        ),
    ] {
        let injection = Scenario::new(asked)
            .stack_in_pages([readable, readable], 1000)
            .with_set_tid_if(entries)
            .tamper(tamper)
            .inject()
            .await;
        let (errno, reason) = refused_after_running(injection, what);
        assert_eq!(errno, Errno::ENOMEM, "{what}");
        assert!(reason.contains(changed), "{what}: {reason}");
        assert!(reason.contains(WHILE_THE_CALL_RAN), "{what}: {reason}");
        assert!(reason.contains(failure), "{what}: {reason}");
    }
}

/// The same while a vfork that creates a task runs leaves a task that Detcore's
/// record of the call may not describe: the run ends by policy, naming the task
/// and what changed.
#[tokio::test]
async fn a_copy_changed_while_a_clone3_created_a_task_ends_the_run_by_policy() {
    let asked = vfork_on_a_stack_of_its_own();
    let readable = libc::PROT_READ | libc::PROT_WRITE;
    let array: &[libc::pid_t] = &[40_001];
    for (what, entries, tamper, changed) in [
        (
            "the struct's flags",
            None,
            Tamper::Struct(0, 0_u64.to_ne_bytes().to_vec()),
            "its copy of the struct changed",
        ),
        (
            "an entry of the array",
            Some(array),
            Tamper::ArrayEntry(0, 40_002),
            "its copy of the set_tid array changed",
        ),
        (
            "the page, made inaccessible once the kernel had read it",
            None,
            Tamper::UnmapAfterRead,
            "its copy of the struct cannot be read back",
        ),
    ] {
        let injection = Scenario::new(asked)
            .stack_in_pages([readable, readable], 1000)
            .with_set_tid_if(entries)
            .tamper(tamper)
            .backend_result(Ok(4242))
            .inject()
            .await;
        assert!(injection.outcome.is_none(), "{what}: the run goes on");
        let reason = injection.policy_refusal.expect("the run ends by policy");
        assert!(reason.contains("created task 4242"), "{what}: {reason}");
        assert!(reason.contains(changed), "{what}: {reason}");
        assert!(reason.contains(WHILE_THE_CALL_RAN), "{what}: {reason}");
    }
}

/// Control for the two tests above: a call that creates a task, and a call
/// that fails, with copies nobody touched, run, and are given their results.
#[tokio::test]
async fn an_untouched_clone3_gives_its_result() {
    let asked = clone_args(NEWPID, SIGCHLD, 0);
    let array: &[libc::pid_t] = &[40_001];
    for (what, entries, result) in [
        ("a task created", None, Ok(4242)),
        ("a task created, with an array", Some(array), Ok(4242)),
        ("a failure", None, Err(Errno::EAGAIN)),
        ("a failure, with an array", Some(array), Err(Errno::EAGAIN)),
    ] {
        let injection = Scenario::new(asked)
            .with_set_tid_if(entries)
            .backend_result(result)
            .inject()
            .await;
        assert!(
            matches!(&injection.outcome, Some(CloneInjection::Ran(got)) if *got == result),
            "{what}: {:?}",
            injection.outcome
        );
        assert!(injection.policy_refusal.is_none(), "{what}");
    }
}

/// What a read of the copies after the call cannot see: a sibling that stores
/// into the copies before the kernel reads them, and puts the old bytes back
/// before the call returns. Where threads are not sequentialized a sibling can
/// do that, and nothing Detcore does after the call tells. The copies on the
/// stack are not protected through the call there, so no call is issued from
/// them: the backend receives nothing, nothing is written to the stack, and the
/// guest gets ENOSYS, which a kernel without `clone3` answers and a C library
/// takes as the cue to call `clone`, whose arguments are in registers. The
/// reason names why.
#[tokio::test]
async fn a_store_put_back_inside_the_call_is_never_run_where_threads_are_not_sequentialized() {
    let readable = libc::PROT_READ | libc::PROT_WRITE;
    let array: &[libc::pid_t] = &[40_001];
    let thread_flags = (libc::CLONE_VM | libc::CLONE_SIGHAND | libc::CLONE_THREAD) as u64;
    let thread = with_child_stack(
        clone_args(thread_flags, 0, 0),
        CHILD_STACK,
        CHILD_STACK_SIZE,
    );
    for (what, asked, entries, result) in [
        ("a process", clone_args(NEWPID, SIGCHLD, 0), None, Ok(4242)),
        (
            "a process that fails",
            clone_args(NEWPID, SIGCHLD, 0),
            None,
            Err(Errno::EAGAIN),
        ),
        (
            "a process with an array",
            clone_args(NEWPID, SIGCHLD, 0),
            Some(array),
            Ok(4242),
        ),
        ("a thread on a stack of its own", thread, None, Ok(4242)),
        (
            "a vfork on the caller's stack",
            clone_args(VFORK_ON_THE_CALLERS_STACK, SIGCHLD, 0),
            None,
            Ok(4242),
        ),
    ] {
        let injection = Scenario::new(asked)
            .unsequentialized()
            .host_maps()
            .stack_in_pages([readable, readable], 1000)
            .with_set_tid_if(entries)
            .tamper(Tamper::StoreThenPutBack(
                32,
                (libc::SIGUSR1 as u64).to_ne_bytes().to_vec(),
            ))
            .backend_result(result)
            .inject()
            .await;
        let ran: Vec<u64> = injection
            .injected
            .iter()
            .map(|call| word_at(&call.bytes, 32))
            .collect();
        assert!(
            injection.injected.is_empty(),
            "{what}: the backend received {} calls, whose exit signals were {ran:?} (the \
             sibling wrote {} and put the old bytes back): the call ran what the sibling wrote",
            injection.injected.len(),
            libc::SIGUSR1,
        );
        assert!(injection.policy_refusal.is_none(), "{what}");
        assert_eq!(
            injection.commits, 0,
            "{what}: nothing is written to the stack"
        );
        let outcome = injection.outcome.expect("the run goes on");
        let (errno, reason) = unavailable(outcome, &injection.injected, what);
        assert_eq!(errno, Errno::ENOSYS, "{what}");
        assert!(reason.contains(NOT_SEQUENTIALIZED), "{what}: {reason}");
    }
}

/// Through the handler, where threads are not sequentialized
/// (`--no-sequentialize-threads`, which `--strace-only` lowers to), a call that
/// Detcore does not answer from its one read and that no chosen-ID plan issues
/// from the page is answered ENOSYS, and nothing is issued: no policy refusal
/// ends the run (a run of that kind would end at the first thread its guest
/// makes, since a C library makes every thread with `clone3`), nothing is
/// staged, and the guest's stack is borrowed only for the clone gate's
/// capget where a clean namespace struct reaches it. With sequentialized threads
/// the same calls are issued.
#[tokio::test]
async fn an_unsequentialized_clone3_is_answered_enosys_through_the_handler() {
    let array: &[libc::pid_t] = &[40_001];
    let thread = with_child_stack(
        clone_args(
            (libc::CLONE_VM | libc::CLONE_SIGHAND | libc::CLONE_THREAD) as u64,
            0,
            0,
        ),
        CHILD_STACK,
        CHILD_STACK_SIZE,
    );
    for (what, asked, entries, issued_when_sequentialized, gate_borrows) in [
        (
            "a process",
            clone_args(NEWPID, SIGCHLD, 0),
            None,
            true,
            (1, 1),
        ),
        (
            "a process with an array",
            clone_args(NEWPID, SIGCHLD, 0),
            Some(array),
            true,
            (0, 0),
        ),
        ("a thread on a stack of its own", thread, None, true, (0, 0)),
        (
            "a vfork on the caller's stack",
            clone_args(VFORK_ON_THE_CALLERS_STACK, SIGCHLD, 0),
            None,
            // The parent of a vfork gives its turn up to the scheduler's
            // vfork barrier, which this double has no scheduler for.
            false,
            (0, 0),
        ),
    ] {
        let run = Scenario::new(asked)
            .unsequentialized()
            .with_set_tid_if(entries)
            .run()
            .await;
        assert_answered(&run, Errno::ENOSYS, what);
        assert_eq!(
            (run.checkouts, run.commit_attempts),
            gate_borrows,
            "{what}: the guest's stack was borrowed past the clone gate's capget"
        );
        if issued_when_sequentialized {
            let run = Scenario::new(asked)
                .sequentialized()
                .with_set_tid_if(entries)
                .run()
                .await;
            assert_eq!(run.injected.len(), 1, "{what}: issued when sequentialized");
        }
    }
}

/// What a subscriber sees of the events of a test: the level and the message of
/// each.
#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<(tracing::Level, String)>>>);

impl tracing::Subscriber for Events {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Message(String);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        self.0
            .lock()
            .unwrap()
            .push((*event.metadata().level(), message.0));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// The first `clone3` of a process that is answered as unavailable is named at
/// warn level, with the reason, and each after it at debug level: a guest that
/// makes many threads makes one such call for each. Tracing caches the interest
/// of each callsite for the whole process, so the test runs in a process of its
/// own.
#[test]
fn an_unavailable_clone3_is_named_once_at_warn_and_after_at_debug() {
    if !crate::scheduler::exec_teardown_tests::in_isolated_log_test(
        module_path!(),
        "an_unavailable_clone3_is_named_once_at_warn_and_after_at_debug",
    ) {
        return;
    }
    let events = Events::default();
    tracing::subscriber::with_default(events.clone(), || {
        for tid in [31, 32, 33] {
            note_clone3_unavailable(DetTid::from_raw(tid), "the reason");
        }
    });
    assert_eq!(
        *events.0.lock().unwrap(),
        [
            (
                tracing::Level::WARN,
                "[detcore, dtid 31] the reason".to_owned()
            ),
            (
                tracing::Level::DEBUG,
                "[detcore, dtid 32] the reason".to_owned()
            ),
            (
                tracing::Level::DEBUG,
                "[detcore, dtid 33] the reason".to_owned()
            ),
        ]
    );
}

/// With sequentialized threads the caller holds its turn from the commit of the
/// copies to the return of the call, so no sibling can have written them, and
/// the copies are not read back: a store that lands anyway (which no thread of
/// a sequentialized run can make) is not looked for, so that nothing the
/// check sees can differ from run to run. A `CLONE_VFORK` parent gives its
/// turn up before it issues the call, so its copies are read back.
#[tokio::test]
async fn a_sequentialized_clone3_is_not_read_back_but_a_vfork_is() {
    let readable = libc::PROT_READ | libc::PROT_WRITE;
    let plain = clone_args(NEWPID, SIGCHLD, 0);
    let vfork = with_child_stack(
        clone_args((libc::CLONE_VFORK | libc::CLONE_VM) as u64, SIGCHLD, 0),
        CHILD_STACK,
        CHILD_STACK_SIZE,
    );
    let rewrite = || Tamper::Struct(32, (libc::SIGUSR1 as u64).to_ne_bytes().to_vec());
    for result in [Ok(4242), Err(Errno::EAGAIN)] {
        // The turn is held: the copy is not read back, and what it holds is
        // not looked at.
        let injection = Scenario::new(plain)
            .sequentialized()
            .stack_in_pages([readable, readable], 1000)
            .tamper(rewrite())
            .backend_result(result)
            .inject()
            .await;
        assert!(
            matches!(&injection.outcome, Some(CloneInjection::Ran(got)) if *got == result),
            "{:?}",
            injection.outcome
        );
        assert!(injection.policy_refusal.is_none());

        // Where threads are not sequentialized nothing is issued from the
        // stack, so there is nothing to read back: the call is answered ENOSYS.
        let injection = Scenario::new(plain)
            .unsequentialized()
            .stack_in_pages([readable, readable], 1000)
            .tamper(rewrite())
            .backend_result(result)
            .inject()
            .await;
        assert!(
            matches!(
                &injection.outcome,
                Some(CloneInjection::Unavailable {
                    errno: Errno::ENOSYS,
                    ..
                })
            ),
            "{:?}",
            injection.outcome
        );
        assert!(injection.injected.is_empty());

        // A sequentialized vfork gave its turn up: read back.
        let injection = Scenario::new(vfork)
            .sequentialized()
            .stack_in_pages([readable, readable], 1000)
            .tamper(rewrite())
            .backend_result(result)
            .inject()
            .await;
        assert!(
            !matches!(&injection.outcome, Some(CloneInjection::Ran(_))),
            "{:?}",
            injection.outcome
        );
    }
}

/// Of the calls a sequentialized run issues from the stack only a vfork is read
/// back, as a check on the scheduler's vfork barrier, and a vfork with a stack
/// of its own, whose child does not run on the copies, is read back whether it
/// created its child or not: a change of the copies is refused. A thread on a
/// stack of its own and a copy of the caller's memory are not read back, since
/// no sibling runs while they do. A child that shares the caller's own stack
/// does write where the copies are, and is the case of
/// [`a_vfork_of_a_sequentialized_run_on_the_callers_stack_is_not_read_back`].
/// The copies are on the guest's own stack, as ptrace stages them (`host_maps`:
/// the host's mappings describe the guest's thread), the one place a child could
/// write them, so that a vfork with a stack of its own that was taken for one on
/// the caller's would not be read back, and fails this test.
#[tokio::test]
async fn a_vfork_on_a_stack_of_its_own_is_read_back_and_no_other_call_of_a_sequentialized_run_is() {
    let readable = libc::PROT_READ | libc::PROT_WRITE;
    let vm = libc::CLONE_VM as u64;
    let vfork = (libc::CLONE_VFORK | libc::CLONE_VM) as u64;
    for (what, flags, stack, watched) in [
        ("a vfork on a stack of its own", vfork, CHILD_STACK, true),
        ("a thread on a stack of its own", vm, CHILD_STACK, false),
        ("a copy of the caller's memory", 0, 0, false),
    ] {
        let size = if stack == 0 { 0 } else { CHILD_STACK_SIZE };
        let asked = with_child_stack(clone_args(flags, SIGCHLD, 0), stack, size);
        let injection = Scenario::new(asked)
            .host_maps()
            .stack_in_pages([readable, readable], 1000)
            .tamper(Tamper::Struct(
                32,
                (libc::SIGUSR1 as u64).to_ne_bytes().to_vec(),
            ))
            .backend_result(Ok(4242))
            .inject()
            .await;
        let read_back = injection.outcome.is_none();
        assert_eq!(read_back, watched, "{what}: {:?}", injection.outcome);
        if !watched {
            assert!(
                matches!(&injection.outcome, Some(CloneInjection::Ran(Ok(4242)))),
                "{what}: {:?}",
                injection.outcome
            );
        }
    }
}

/// Where a test puts a pointer of a call: below the end of the arena a backend
/// lends, or below the guest's stack pointer.
#[derive(Clone, Copy)]
enum PointerAt {
    BelowTheArenasEnd(usize),
    BelowTheStackPointer(usize),
}

/// The copies lie where the backend's scratch puts them, and a pointer of the
/// call that leads into them is refused, whatever the backend. Here the backend
/// lends an arena of its own, nowhere near the guest's stack pointer, so a
/// check against a place presumed below the stack pointer finds nothing where
/// the copies are, and refuses a pointer where nothing was staged. The copies
/// are the struct's 512 bytes at the end of the arena, and with an array the
/// array's 128 bytes there and the struct's below them. The kernel writes four
/// bytes through each pointer.
#[tokio::test]
async fn a_clone3_pointer_into_the_copies_of_a_lent_arena_is_refused_not_one_below_the_stack_pointer()
 {
    use PointerAt::BelowTheArenasEnd as ArenaEnd;
    use PointerAt::BelowTheStackPointer as StackPointer;
    const RSP: usize = 0x7ffe_0000_0000;
    for (what, at, array, into_copies) in [
        ("the struct's copy", ArenaEnd(100), false, true),
        (
            "the first byte of the struct's copy",
            ArenaEnd(512),
            false,
            true,
        ),
        ("one byte of the struct's copy", ArenaEnd(515), false, true),
        ("just below the struct's copy", ArenaEnd(516), false, false),
        ("just above the copies", ArenaEnd(0), false, false),
        ("the array's copy", ArenaEnd(100), true, true),
        (
            "the struct's copy, below an array's",
            ArenaEnd(600),
            true,
            true,
        ),
        (
            "just below the copies of a struct and an array",
            ArenaEnd(644),
            true,
            false,
        ),
        // Where a place presumed below the stack pointer would be: nothing is
        // staged there, so the call is issued.
        (
            "where the presumed region is",
            StackPointer(200),
            false,
            false,
        ),
        (
            "where the presumed region is, with an array",
            StackPointer(700),
            true,
            false,
        ),
    ] {
        let scenario = || {
            let scratch = Box::new([0_u8; 4096]);
            let end = arena_rsp(&scratch);
            let pointer = match at {
                PointerAt::BelowTheArenasEnd(below) => end - below,
                PointerAt::BelowTheStackPointer(below) => RSP - below,
            };
            let asked = with_pointer(clone_args(0, SIGCHLD, 0), CHILD_TID, pointer as u64);
            let scenario = Scenario::new(asked).scratch(scratch).with_lent_arena(RSP);
            let scenario = if array {
                scenario.with_set_tid(&[40_001])
            } else {
                scenario
            };
            (scenario, end)
        };
        let (first, end) = scenario();
        let (injection, injected) = first.injection().await;
        if into_copies {
            let (errno, reason) = refusal(injection, &injected, what);
            assert_eq!(errno, Errno::ENOMEM, "{what}");
            assert!(reason.contains(POINTER_INTO_COPIES), "{what}: {reason}");
            assert_answered(&scenario().0.run().await, Errno::ENOMEM, what);
        } else {
            let call = issued(&injection, &injected, what);
            // Staged at the end of the lent arena, as the backend's scratch
            // puts them, and not below the stack pointer.
            let staged = if array { 640 } else { 512 };
            assert_eq!(call.address + staged, end, "{what}: where the copy is");
        }
    }
}

/// An array that Detcore proved unreadable (the host's mappings show that every
/// kernel's read of it faults) is staged as one that cannot be read: the call
/// is issued with the guest's other fields as they were read and its `set_tid`
/// word naming an address that no mapping covers. A sibling thread that maps
/// memory at the guest's array while the call runs cannot make the kernel read
/// an array that Detcore never saw: the kernel's read of it still faults. An
/// array whose shape every kernel refuses before it reads it (more entries than
/// PID namespaces nest) is not proved unreadable, and its pointer is left as
/// the guest's.
#[tokio::test]
async fn an_array_proved_unreadable_is_staged_as_one_that_cannot_be_read() {
    let pages = Pages::new(libc::PROT_NONE, libc::PROT_NONE);
    let asked = |entries: u64| {
        with_word(
            with_word(clone_args(0, SIGCHLD, 0), SET_TID, pages.base as u64),
            SET_TID_SIZE,
            entries,
        )
    };
    let named = asked(2);
    let injection = Scenario::new(named)
        .host_maps()
        .sibling_maps(pages.base, &[40_001, 40_002])
        .inject()
        .await;
    assert!(
        matches!(
            injection.outcome,
            Some(CloneInjection::Ran(Err(Errno::EFAULT)))
        ),
        "{:?}",
        injection.outcome
    );
    let [call] = injection.injected.as_slice() else {
        panic!("the backend received {} calls", injection.injected.len());
    };
    assert!(
        call.set_tid.is_none(),
        "the kernel read an array that Detcore never saw: {:?}",
        call.set_tid
    );
    assert_eq!(word_at(&call.bytes, SET_TID), CLONE3_UNREADABLE_ARRAY);
    assert_eq!(call.bytes[..SET_TID], named[..SET_TID], "before set_tid");
    assert_eq!(
        call.bytes[SET_TID + 8..],
        named[SET_TID + 8..],
        "after set_tid"
    );

    // Too many entries: the kernel refuses the shape before it reads anything,
    // and nothing is proved unreadable, so the pointer is the guest's own.
    let named = asked(MAX_ENTRIES as u64 + 1);
    let (injection, injected) = Scenario::new(named).host_maps().injection().await;
    let call = issued(&injection, &injected, "an array of too many entries");
    assert_eq!(word_at(&call.bytes, SET_TID), pages.base as u64);
}

/// A struct of each size the kernel takes is issued at the size it named, with
/// the bytes it held: the staging adds nothing to a short struct and loses
/// nothing of it, and the kernel zero-extends it as it would the guest's. Fields
/// that lie past the size are not read, though the guest's memory holds them: a
/// `set_tid` array that a longer struct would name is none that a shorter one
/// does, and no id of it is asked about. A struct that ends between the
/// array's address and its count names an address without a count, which every
/// kernel answers EINVAL (`copy_clone_args_from_user`): Detcore answers it from
/// the one read, and nothing reaches the backend.
#[tokio::test]
async fn a_clone3_struct_of_each_size_the_kernel_takes_is_issued_at_that_size() {
    let asked = clone_args(NEWPID, SIGCHLD, 0x1000);
    // 64 bytes (the first version), 72 (the array's address but not its count),
    // 80 (the second version's array fields) and 88 (the last version).
    for size in [64, 72, 80, 88] {
        // No array: the struct is issued at the size it named, as it was.
        let run = Scenario::new(asked).names_size(size).run().await;
        let call = assert_one_call(&run);
        assert_eq!(call.size, size, "the size the backend was given");
        assert_eq!(call.bytes, run.asked[..size], "{size}: the bytes it ran");

        // An array named past the size is not read, and one named within it is.
        let run = Scenario::new(asked)
            .with_set_tid(&[40_001])
            .names_size(size)
            .run()
            .await;
        match size {
            64 => {
                let call = assert_one_call(&run);
                assert_eq!(call.size, size, "{size}: the size the backend was given");
                assert_eq!(call.bytes, run.asked[..size], "{size}: the bytes it ran");
                assert!(call.set_tid.is_none(), "{size}: no array is named");
                assert!(run.checked_ids.is_empty(), "{size}: no id is asked about");
            }
            72 => {
                assert_answered(&run, Errno::EINVAL, "an address without a count");
                assert!(run.checked_ids.is_empty(), "{size}: no id is asked about");
            }
            _ => {
                let call = assert_one_call(&run);
                assert_eq!(call.size, size, "{size}: the size the backend was given");
                let (address, entries) = call.set_tid.as_ref().expect("an array is named");
                assert_eq!(entries, &[40_001], "{size}");
                assert_ne!(*address, run.tids_address, "{size}: the array is staged");
                assert_eq!(word_at(&call.bytes, SET_TID), *address as u64);
                assert_eq!(call.bytes[..SET_TID], run.asked[..SET_TID], "{size}");
            }
        }
    }
}

/// A struct is taken to exactly its size, as `copy_from_user` takes it: one that
/// ends at the last byte of a mapping is read whole, whatever its version, and
/// one that reaches into the page after it, which no access of the guest's
/// reads, is not given as bytes. With the host's mappings that read is proved
/// to fault, as the kernel's is (EFAULT); without them it is unreadable, with
/// the flags that could be read alone.
#[test]
fn a_clone3_struct_at_the_end_of_a_mapping_is_read_to_its_size() {
    let pages = Pages::new(libc::PROT_READ | libc::PROT_WRITE, libc::PROT_NONE);
    let end = pages.base + PAGE;
    let memory = LocalMemory::new();
    let mut writer = LocalMemory::new();
    let host = FaultWitness::HostMaps(std::process::id() as i32);
    let bytes: Vec<u8> = (1..=ARGS_SIZE as u8).collect();
    let call = |at: usize, size: usize| {
        syscalls::Clone3::new()
            .with_args(AddrMut::from_raw(at))
            .with_size(size)
    };
    let mut put = |at: usize, size: usize| {
        writer
            .write_exact(AddrMut::<u8>::from_raw(at).unwrap(), &bytes[..size])
            .unwrap();
    };
    for size in [64, 72, 80, ARGS_SIZE] {
        let at = end - size;
        put(at, size);
        for witness in [FaultWitness::Unproven, host] {
            assert_eq!(
                read_clone_args(&memory, witness, &call(at, size)),
                Clone3Read::Bytes(bytes[..size].to_vec()),
                "{size}"
            );
        }
    }
    // 88 bytes from 64 before the end: the last 24 lie in the page after it.
    let at = end - 64;
    put(at, 64);
    let flags = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
    assert_eq!(
        read_clone_args(&memory, FaultWitness::Unproven, &call(at, ARGS_SIZE)),
        Clone3Read::Unreadable { flags: Some(flags) }
    );
    assert_eq!(
        read_clone_args(&memory, host, &call(at, ARGS_SIZE)),
        Clone3Read::Refused(Errno::EFAULT)
    );
    // Wholly in that page: not even the flags can be read.
    assert_eq!(
        read_clone_args(&memory, FaultWitness::Unproven, &call(end, ARGS_SIZE)),
        Clone3Read::Unreadable { flags: None }
    );
    assert_eq!(
        read_clone_args(&memory, host, &call(end, ARGS_SIZE)),
        Clone3Read::Refused(Errno::EFAULT)
    );
}

/// A child that shares the caller's memory runs on the stack its struct names,
/// which is no place for the copies: the restore of the guest's bytes under them
/// would undo what the child writes there. A call whose child stack reaches the
/// copies is refused by name and not run; one whose stack does not is issued,
/// and so is one whose child has memory of its own, which no restore reaches.
/// The copies lie from 640 bytes to 128 bytes below the stack pointer.
#[tokio::test]
async fn a_child_stack_that_reaches_the_copies_is_refused_by_name_not_run() {
    const CLONE_VM: u64 = libc::CLONE_VM as u64;
    for (what, flags, below, size, reaches) in [
        ("a stack over the copies", CLONE_VM, 1000, 600, true),
        (
            "a stack that ends where the copies begin",
            CLONE_VM,
            700,
            60,
            false,
        ),
        (
            "a stack that ends one byte into the copies",
            CLONE_VM,
            700,
            61,
            true,
        ),
        (
            "a stack that begins where the copies end",
            CLONE_VM,
            128,
            64,
            false,
        ),
        (
            "a stack that begins one byte into the copies",
            CLONE_VM,
            129,
            64,
            true,
        ),
        ("a stack far below the copies", CLONE_VM, 3000, 1000, false),
        (
            "a forked child's stack over the copies",
            0,
            1000,
            600,
            false,
        ),
    ] {
        let scenario = || {
            let scratch = Box::new([0_u8; 4096]);
            let stack = (arena_rsp(&scratch) - below) as u64;
            let asked = with_word(
                with_word(clone_args(flags, SIGCHLD, 0), STACK, stack),
                STACK_SIZE,
                size,
            );
            Scenario::new(asked).scratch(scratch)
        };
        let (injection, injected) = scenario().injection().await;
        if reaches {
            let (errno, reason) = refusal(injection, &injected, what);
            assert_eq!(errno, Errno::ENOMEM, "{what}");
            assert!(reason.contains(POINTER_INTO_COPIES), "{what}: {reason}");
            assert_answered(&scenario().run().await, Errno::ENOMEM, what);
        } else {
            issued(&injection, &injected, what);
        }
    }
}

/// A struct that every kernel refuses is answered at the top of
/// `handle_clone_family`, before the handler takes any step toward a child:
/// the thread's once-only record of its external parent (the first of them,
/// the one that sets `external_parent_checked`), the withdrawal of the signal
/// actions a child would share, the count of tasks that may be in the making.
/// The injection step gives the same answer for such a read, so the answer
/// alone does not tell an early answer from a late one; that flag does, and an
/// ordinary call, which passes the point, shows that it is set where the
/// handler goes on.
#[tokio::test]
async fn a_struct_every_kernel_refuses_is_answered_before_the_handlers_bookkeeping() {
    let asked = clone_args(NEWPID, SIGCHLD, 0);
    let ordinary = Scenario::new(asked).run().await;
    assert!(
        ordinary.bookkeeping_begun,
        "an ordinary call goes on to the bookkeeping of a child"
    );
    for (what, size, errno) in [
        ("a size under the first version", 32, Errno::EINVAL),
        ("a size over a page", 8192, Errno::E2BIG),
    ] {
        let run = Scenario::new(asked).names_size(size).run().await;
        assert_answered(&run, errno, what);
        assert!(
            !run.bookkeeping_begun,
            "{what}: answered after the bookkeeping began"
        );
        let run = Scenario::new(asked)
            .names_size(size)
            .chosen_ids()
            .run()
            .await;
        assert_answered(&run, errno, what);
        assert!(
            !run.bookkeeping_begun,
            "{what}, choosing the IDs: answered after the bookkeeping began"
        );
    }
}

/// The reserved-input page of a backend, which belongs to the task `tid`:
/// granted, as a run's task is once the scheduler has admitted it.
fn reserved_page(tid: i32) -> (ReservedInputControl, InputTaskId) {
    let control = ReservedInputControl::new_backend().unwrap();
    let task = control.backend_register_root(tid, tid).unwrap().task;
    control
        .backend_set_layout(
            task,
            ReservedInputLayout {
                base: reverie::reserved_input::RESERVED_INPUT_BASE,
                page_bytes: PAGE,
                #[cfg(target_arch = "x86_64")]
                abi: InputAbi::X86_64,
                #[cfg(target_arch = "aarch64")]
                abi: InputAbi::Aarch64,
            },
        )
        .unwrap();
    control.grant(task, InputGrantKind::Ordinary).unwrap();
    (control, task)
}

/// Whether `address` lies in the reserved-input page.
fn in_the_page(address: u64) -> bool {
    let base = reverie::reserved_input::RESERVED_INPUT_BASE;
    (base..base + PAGE as u64).contains(&address)
}

/// A `clone3` planned for a chosen ID, in a run whose backend has the
/// reserved-input page, is issued from the page: what the backend runs is an
/// image that Detcore wrote there from the struct it read, which no thread of
/// the guest can write. No byte of the guest's stack is written for the call
/// or even borrowed (the double counts every request for its scratch), which
/// the guest's own memory can tell: a forked child's copy of the range below
/// its stack pointer holds what a call staged there. A sibling's store into the
/// guest's struct after Detcore read it reaches nothing.
#[tokio::test]
async fn a_chosen_clone3_is_issued_from_the_page_not_from_copies_on_the_stack() {
    let asked = clone_args(NEWPID, SIGCHLD, 0);
    let stores = clone_args(0, libc::SIGUSR1 as u64, 0x1000);
    let injection = Scenario::new(asked)
        .sibling_stores(stores)
        .chosen_ids()
        .sequentialized()
        .with_page(&[Ok(5001)])
        .plan(ClonePlan::Chosen(ChosenId::for_test(
            asked, ARGS_SIZE, 5001,
        )))
        .inject()
        .await;
    assert!(
        matches!(injection.outcome, Some(CloneInjection::Ran(Ok(5001)))),
        "{:?}",
        injection.outcome
    );
    assert_eq!(injection.checkouts, 0, "the guest's stack was borrowed");
    assert_eq!(
        injection.commits, 0,
        "copies were staged on the guest's stack"
    );
    assert_eq!(injection.host_ids_given, 0, "the task has the ID chosen");
    assert_not_issued(&injection.injected, "a call from the guest's memory");
    let [call] = injection.page_calls.as_slice() else {
        panic!("the page issued {} calls", injection.page_calls.len());
    };
    // The struct that was read, with the array the plan names in place of the
    // guest's: its pointer and count. Both lie in the page.
    assert_eq!(call.bytes[..SET_TID], asked[..SET_TID]);
    assert_eq!(word_at(&call.bytes, SET_TID_SIZE), 1);
    assert_eq!(call.bytes[SET_TID_SIZE + 8..], asked[SET_TID_SIZE + 8..]);
    assert_eq!(call.entries, [5001]);
    assert!(in_the_page(call.address as u64), "{:#x}", call.address);
    assert!(in_the_page(word_at(&call.bytes, SET_TID)));
    assert_ne!(call.address, injection.address, "the guest's own struct");
}

/// Where the rewrite cannot have its ID (the host refuses it with `EPERM`) and
/// the run takes host IDs, the guest's own call is issued as made, from the
/// page too: the struct that was read, with no array, as the guest gave none.
/// A task it creates has a host ID, which the global state is told of.
#[tokio::test]
async fn a_chosen_clone3_the_host_refuses_is_issued_as_made_from_the_page_too() {
    let asked = clone_args(0, SIGCHLD, 0);
    let injection = Scenario::new(asked)
        .chosen_ids()
        .sequentialized()
        .with_page(&[Err(Errno::EPERM), Ok(6000)])
        .plan(ClonePlan::Chosen(ChosenId::for_test(
            asked, ARGS_SIZE, 5001,
        )))
        .inject()
        .await;
    assert!(
        matches!(injection.outcome, Some(CloneInjection::Ran(Ok(6000)))),
        "{:?}",
        injection.outcome
    );
    assert_eq!(injection.checkouts, 0, "the guest's stack was borrowed");
    assert_not_issued(&injection.injected, "a call from the guest's memory");
    assert_eq!(injection.host_ids_given, 1, "the task has a host ID");
    let [rewrite, as_made] = injection.page_calls.as_slice() else {
        panic!("the page issued {} calls", injection.page_calls.len());
    };
    assert_eq!(rewrite.entries, [5001]);
    assert!(as_made.entries.is_empty());
    assert_eq!(
        as_made.bytes,
        asked.to_vec(),
        "as made: the struct that was read, and no array"
    );
    assert!(in_the_page(as_made.address as u64));
}

/// Every plan that is not a chosen ID is issued from copies on the stack, as in
/// a run with no page: the page is for what a chosen-ID plan makes, which a
/// call issued as made, a call every kernel refuses and a call the kernel
/// numbers are not.
#[tokio::test]
async fn a_plan_that_is_not_a_chosen_id_is_issued_from_the_stack_copy_in_a_run_with_the_page() {
    let asked = clone_args(NEWPID, SIGCHLD, 0);
    for (what, plan) in every_plan(&asked) {
        if matches!(plan, ClonePlan::Chosen(_)) {
            continue;
        }
        let injection = Scenario::new(asked)
            .chosen_ids()
            .sequentialized()
            .with_page(&[Ok(5001)])
            .plan(plan)
            .inject()
            .await;
        let outcome = injection.outcome.as_ref().expect("the run goes on");
        let call = issued(outcome, &injection.injected, what);
        assert_eq!(call.bytes, asked.to_vec(), "{what}");
        assert_ne!(call.address, injection.address, "{what}");
        assert_eq!(injection.commits, 1, "{what}: staged on the stack, once");
        assert!(
            injection.page_calls.is_empty(),
            "{what}: a call was issued from the page"
        );
    }
}

/// A chosen-ID call that the page cannot issue as made goes on to be issued
/// from copies on the stack, as made: a `CLONE_VFORK` call, whose parent
/// waits for the child while the page serves its other calls, after the
/// rewrite the page did issue; and any call, where an earlier call left the
/// page exposed and it can hold none.
#[tokio::test]
async fn a_chosen_clone3_the_page_cannot_issue_as_made_is_issued_from_the_stack_copy() {
    let vfork = (libc::CLONE_VFORK | libc::CLONE_VM) as u64;
    let vfork_asked =
        with_child_stack(clone_args(vfork, SIGCHLD, 0), CHILD_STACK, CHILD_STACK_SIZE);
    let plain = clone_args(0, SIGCHLD, 0);
    for (what, asked, scenario, from_the_page) in [
        (
            "a vfork whose ID the host refuses",
            vfork_asked,
            Scenario::new(vfork_asked).with_page(&[Err(Errno::EPERM)]),
            1,
        ),
        (
            "a page that an earlier call left exposed",
            plain,
            Scenario::new(plain).with_page(&[Ok(5001)]).page_exposed(),
            0,
        ),
    ] {
        let injection = scenario
            .chosen_ids()
            .sequentialized()
            .plan(ClonePlan::Chosen(ChosenId::for_test(
                asked, ARGS_SIZE, 5001,
            )))
            .backend_result(Ok(4242))
            .inject()
            .await;
        assert!(
            matches!(injection.outcome, Some(CloneInjection::Ran(Ok(4242)))),
            "{what}: {:?}",
            injection.outcome
        );
        assert_eq!(injection.page_calls.len(), from_the_page, "{what}");
        assert_eq!(
            injection.host_ids_given, 1,
            "{what}: the task has a host ID"
        );
        let [call] = injection.injected.as_slice() else {
            panic!(
                "{what}: the backend received {} calls from the guest's memory",
                injection.injected.len()
            );
        };
        assert_eq!(
            call.bytes,
            asked.to_vec(),
            "{what}: as made, from the copy of the struct that was read"
        );
        assert_ne!(call.address, injection.address, "{what}");
        assert_eq!(injection.commits, 1, "{what}: staged on the stack, once");
    }
}

/// A call that a chosen-ID run keeps on the guest's stack, though its backend
/// has the page, and what the run does with it.
struct StackStaged {
    what: &'static str,
    /// The struct the backend runs, but for the word that names an array, which
    /// is where a copy of the array was staged.
    ran: [u8; ARGS_SIZE],
    scenario: Scenario,
    /// How many calls the page issues first: the rewrite that the host refused,
    /// for a vfork.
    from_the_page: usize,
    /// How often the global state is told of a task with a host ID.
    host_ids: usize,
}

/// The one entry of the `set_tid` array that the guest of the first of
/// [`stack_staged_calls`] names.
const GUEST_OWN: libc::pid_t = 40_001;

/// Every way a call of a run that chooses the guest's IDs is kept on the
/// guest's stack beside a page, which the backend answers with a new task, in
/// three kinds: a call that is not a rewrite the page takes (a call the guest
/// chose its own IDs for; a call issued as made from the start; a vfork whose
/// chosen ID the host refuses, which the page cannot issue as made); a page
/// that an earlier call left exposed, so that it can hold no call; and a call
/// that names the page, which the page cannot hold either, in each of the
/// seven ways it can: its inputs (its own struct, and its own `set_tid` array)
/// and the outputs and addresses that its flags make active (the pidfd, the
/// child tid, the parent tid, the child stack, the TLS). Three, one and seven:
/// eleven cases.
fn stack_staged_calls() -> Vec<StackStaged> {
    /// The offset of `tls` in `struct clone_args`.
    const TLS: usize = 56;
    let at = |offset: u64| reverie::reserved_input::RESERVED_INPUT_BASE + offset;
    let plain = clone_args(0, SIGCHLD, 0);
    let vfork = (libc::CLONE_VFORK | libc::CLONE_VM) as u64;
    let vfork_asked =
        with_child_stack(clone_args(vfork, SIGCHLD, 0), CHILD_STACK, CHILD_STACK_SIZE);
    let chosen =
        |asked: [u8; ARGS_SIZE]| ClonePlan::Chosen(ChosenId::for_test(asked, ARGS_SIZE, 5001));
    let in_a_chosen_run = |asked: [u8; ARGS_SIZE]| {
        Scenario::new(asked)
            .chosen_ids()
            .sequentialized()
            .backend_result(Ok(4242))
    };
    // The page would take the rewrite, but not the call, which names the page.
    let names_the_page = |what: &'static str, asked: [u8; ARGS_SIZE]| StackStaged {
        what,
        ran: asked,
        scenario: in_a_chosen_run(asked)
            .with_page(&[Ok(5001)])
            .plan(chosen(asked)),
        from_the_page: 0,
        host_ids: 1,
    };
    vec![
        StackStaged {
            what: "the guest chose its own IDs",
            ran: with_word(plain, SET_TID_SIZE, 1),
            scenario: in_a_chosen_run(plain)
                .with_set_tid(&[GUEST_OWN])
                .with_page(&[Ok(5001)])
                .plan(ClonePlan::GuestChosen),
            from_the_page: 0,
            host_ids: 0,
        },
        StackStaged {
            what: "issued as made from the start",
            ran: plain,
            scenario: in_a_chosen_run(plain)
                .with_page(&[Ok(5001)])
                .plan(ClonePlan::AsMade {
                    reason: "a test".to_owned(),
                }),
            from_the_page: 0,
            host_ids: 1,
        },
        StackStaged {
            what: "a vfork whose chosen ID the host refuses",
            ran: vfork_asked,
            scenario: in_a_chosen_run(vfork_asked)
                .with_page(&[Err(Errno::EPERM)])
                .plan(chosen(vfork_asked)),
            from_the_page: 1,
            host_ids: 1,
        },
        StackStaged {
            what: "a page that an earlier call left exposed",
            ran: plain,
            scenario: in_a_chosen_run(plain)
                .with_page(&[Ok(5001)])
                .page_exposed()
                .plan(chosen(plain)),
            from_the_page: 0,
            host_ids: 1,
        },
        names_the_page(
            "a pidfd output that names the page",
            with_word(
                clone_args(libc::CLONE_PIDFD as u64, SIGCHLD, 0),
                PIDFD,
                at(0x10),
            ),
        ),
        names_the_page(
            "a child tid output that names the page",
            clone_args(libc::CLONE_CHILD_SETTID as u64, SIGCHLD, at(0x10)),
        ),
        names_the_page(
            "a parent tid output that names the page",
            with_word(
                clone_args(libc::CLONE_PARENT_SETTID as u64, SIGCHLD, 0),
                PARENT_TID,
                at(0x10),
            ),
        ),
        names_the_page(
            "a child stack that names the page",
            with_word(with_word(plain, STACK, at(0x800)), STACK_SIZE, 0x100),
        ),
        names_the_page(
            "a TLS that names the page",
            with_word(
                clone_args(libc::CLONE_SETTLS as u64, SIGCHLD, 0),
                TLS,
                at(0x10),
            ),
        ),
        // The guest's own struct lies in the page, which the page cannot then
        // hold the image of (it is memory of the guest's, which the image
        // would overwrite): the struct is read from there, as it is where a
        // guest maps the page.
        {
            let in_the_page = put_in_the_page(0x400, &plain);
            StackStaged {
                what: "a struct that lies in the page",
                ran: plain,
                scenario: in_a_chosen_run(plain)
                    .names_address(in_the_page as usize)
                    .with_page(&[Ok(5001)])
                    .plan(chosen(plain)),
                from_the_page: 0,
                host_ids: 1,
            }
        },
        // The guest's own `set_tid` array lies in the page, and the plan adds
        // an entry to it.
        {
            let array = put_in_the_page(0x200, &GUEST_OWN.to_ne_bytes());
            let asked = with_word(with_word(plain, SET_TID, array), SET_TID_SIZE, 1);
            StackStaged {
                what: "a set_tid array that lies in the page",
                ran: with_word(asked, SET_TID, 0),
                scenario: in_a_chosen_run(asked)
                    .with_page(&[Ok(5001)])
                    .plan(ClonePlan::Chosen(ChosenId::for_test_with_guest_array(
                        asked,
                        ARGS_SIZE,
                        &[GUEST_OWN],
                        5001,
                    ))),
                from_the_page: 0,
                host_ids: 1,
            }
        },
    ]
}

/// What one issue of a call leaves for a record of it to differ in: the answer,
/// what the backend was given (the struct, less the word that names a copy's
/// array, and the entries it reads there), what Detcore recorded of it, what
/// the page was given, how often the guest's stack was borrowed and committed
/// to, and how often a host ID was reported. Not an address, which is the
/// double's own.
fn shape_of(injection: &Injection) -> String {
    let calls: Vec<_> = injection
        .injected
        .iter()
        .map(|call| {
            let mut bytes = call.bytes.clone();
            bytes[SET_TID..SET_TID + 8].fill(0);
            let entries = call.set_tid.as_ref().map(|(_, entries)| entries.clone());
            (call.size, recorded(call), bytes, entries)
        })
        .collect();
    let page: Vec<_> = injection
        .page_calls
        .iter()
        .map(|call| (call.bytes.clone(), call.entries.clone()))
        .collect();
    format!(
        "{:?}; calls {calls:?}; page {page:?}; checkouts {}, commits {}, host IDs {}",
        injection.outcome, injection.checkouts, injection.commits, injection.host_ids_given
    )
}

/// The calls that a chosen-ID run keeps on the guest's stack beside a page are
/// each issued from one copy of the struct that was read, staged on the stack
/// once, and not from the page: the page issues nothing for them, but for the
/// rewrite that failed for a vfork. A task they create has a host ID, which is
/// reported, but where the guest chose its own IDs; and each is issued the same
/// way each time it is made: what the backend is given, what Detcore recorded
/// of it, and what it reported do not change, whatever addresses the copies are
/// at.
#[tokio::test]
async fn the_calls_a_chosen_run_keeps_on_the_stack_are_issued_the_same_way_every_time() {
    let mut shapes = Vec::new();
    for _ in 0..2 {
        let mut shape = Vec::new();
        for StackStaged {
            what,
            ran,
            scenario,
            from_the_page,
            host_ids,
        } in stack_staged_calls()
        {
            let injection = scenario.inject().await;
            assert!(
                matches!(injection.outcome, Some(CloneInjection::Ran(Ok(4242)))),
                "{what}: {:?}",
                injection.outcome
            );
            assert_eq!(
                injection.page_calls.len(),
                from_the_page,
                "{what}: calls issued from the page"
            );
            assert_eq!(
                injection.host_ids_given, host_ids,
                "{what}: tasks reported as having a host ID"
            );
            let [call] = injection.injected.as_slice() else {
                panic!(
                    "{what}: the backend received {} calls from the guest's memory",
                    injection.injected.len()
                );
            };
            assert_ne!(
                call.address, injection.address,
                "{what}: issued from the guest's own struct"
            );
            assert_eq!(injection.commits, 1, "{what}: staged on the stack, once");
            let mut bytes = call.bytes.clone();
            bytes[SET_TID..SET_TID + 8].fill(0);
            assert_eq!(bytes, ran.to_vec(), "{what}: the struct that was read");
            let entries = call.set_tid.as_ref().map(|(address, entries)| {
                assert_ne!(
                    *address, injection.tids_address,
                    "{what}: issued with the guest's own array"
                );
                entries.as_slice()
            });
            let guests_own: &[libc::pid_t] = &[GUEST_OWN];
            assert_eq!(
                entries,
                (word_at(&ran, SET_TID_SIZE) != 0).then_some(guests_own),
                "{what}: an array where the guest gave one"
            );
            shape.push((what, shape_of(&injection)));
        }
        shapes.push(shape);
    }
    let [first, second] = shapes.as_slice() else {
        unreachable!("two issues were made")
    };
    assert_eq!(first.len(), 11, "the cases that were issued");
    for ((what, issued_first), (_, issued_second)) in first.iter().zip(second) {
        assert_eq!(
            issued_first, issued_second,
            "{what}: issued differently the second time"
        );
    }
}

/// The pointers of the struct that the call's flags do not use are never read
/// or written by the kernel (`pidfd` only for `CLONE_PIDFD`, `child_tid` only
/// for `CLONE_CHILD_SETTID` or `CLONE_CHILD_CLEARTID`, `parent_tid` only for
/// `CLONE_PARENT_SETTID`: `copy_process` and `kernel_clone`, kernel/fork.c), so
/// such a call is as valid as one that leaves them zero. Whatever such a
/// pointer holds, an address in the copies included, the call is staged and
/// issued, and the kernel's answer is the guest's.
#[tokio::test]
async fn a_clone3_pointer_that_its_flags_do_not_use_is_not_checked() {
    let all = PIDFD_FLAG | CHILD_SETTID | CHILD_CLEARTID | PARENT_SETTID;
    for (what, field, uses) in [
        ("pidfd", PIDFD, PIDFD_FLAG),
        ("child_tid", CHILD_TID, CHILD_SETTID | CHILD_CLEARTID),
        ("parent_tid", PARENT_TID, PARENT_SETTID),
    ] {
        for (flags_what, flags) in [
            ("no flag", 0),
            ("the flags of the other two pointers", all & !uses),
        ] {
            let name = format!("{what}, with {flags_what}");
            let scenario = || {
                let scratch = Box::new([0_u8; 4096]);
                let into_copies = (arena_rsp(&scratch) - 200) as u64;
                // The other two pointers lead where no copy lies, and not to
                // one place (a pidfd and a parent tid at one address is
                // EINVAL).
                let asked = with_word(clone_args(flags, SIGCHLD, 0x3000), PIDFD, 0x1000);
                let asked = with_word(asked, PARENT_TID, 0x2000);
                Scenario::new(with_word(asked, field, into_copies)).scratch(scratch)
            };
            let (injection, injected) = scenario().injection().await;
            issued(&injection, &injected, &name);
            // The whole call reaches the backend once, from a copy.
            let run = scenario().run().await;
            let call = assert_one_call(&run);
            assert_ne!(call.address, run.address, "{name}: the guest's own struct");
        }
    }
}

/// `CLONE_CHILD_CLEARTID` makes the kernel use `child_tid` as well (the child
/// clears it when it exits), so the pointer is checked for either flag, as it
/// is for the pointers of `CLONE_PIDFD` and `CLONE_PARENT_SETTID`.
#[tokio::test]
async fn a_pointer_that_a_flag_makes_the_kernel_use_is_refused_for_each_flag() {
    for (what, flags, field) in [
        ("CLONE_CHILD_SETTID", CHILD_SETTID, CHILD_TID),
        ("CLONE_CHILD_CLEARTID", CHILD_CLEARTID, CHILD_TID),
        (
            "both child_tid flags",
            CHILD_SETTID | CHILD_CLEARTID,
            CHILD_TID,
        ),
        ("CLONE_PIDFD", PIDFD_FLAG, PIDFD),
        ("CLONE_PARENT_SETTID", PARENT_SETTID, PARENT_TID),
        (
            "every flag of the three",
            PIDFD_FLAG | CHILD_SETTID | PARENT_SETTID,
            PARENT_TID,
        ),
    ] {
        let scratch = Box::new([0_u8; 4096]);
        let pointer = (arena_rsp(&scratch) - 200) as u64;
        // The other two pointers lead where no copy lies, and not to one place.
        let asked = with_word(clone_args(flags, SIGCHLD, 0x3000), PIDFD, 0x1000);
        let asked = with_word(asked, PARENT_TID, 0x2000);
        let asked = with_word(asked, field, pointer);
        let (injection, injected) = Scenario::new(asked).scratch(scratch).injection().await;
        let (errno, reason) = refusal(injection, &injected, what);
        assert_eq!(errno, Errno::ENOMEM, "{what}");
        assert!(reason.contains(POINTER_INTO_COPIES), "{what}: {reason}");
    }
}

/// A `set_tid` array that Linux does not read cannot be one a pointer of the
/// call leads into the copies of: where its address and its count disagree, or
/// it names more entries than PID namespaces nest, `copy_clone_args_from_user`
/// fails the call with EINVAL before it reads the array. The staging does not
/// stop such a call, and the whole call is answered EINVAL, from the one read,
/// whatever its pointer holds.
#[tokio::test]
async fn a_set_tid_array_that_linux_does_not_read_is_not_checked() {
    for (what, count) in [
        (
            "more entries than PID namespaces nest",
            MAX_ENTRIES as u64 + 1,
        ),
        ("an address and a count of zero", 0),
    ] {
        let scenario = || {
            let scratch = Box::new([0_u8; 4096]);
            let pointer = (arena_rsp(&scratch) - 200) as u64;
            let asked = with_word(clone_args(0, SIGCHLD, 0), SET_TID, pointer);
            Scenario::new(with_word(asked, SET_TID_SIZE, count)).scratch(scratch)
        };
        let (injection, injected) = scenario().injection().await;
        issued(&injection, &injected, what);
        assert_answered(&scenario().run().await, Errno::EINVAL, what);
    }
}

/// A call that Linux fails before it uses the pointers of its struct keeps the
/// failure, whatever its pointers hold: a nonzero byte past the 88 bytes of the
/// struct is E2BIG, the first check after the two on the size, and flags that
/// Linux refuses are EINVAL, even where a `set_tid` array is read first
/// (`copy_struct_from_user`, `copy_clone_args_from_user`, `clone3_args_valid`
/// and `copy_process`, kernel/fork.c). Detcore stages such a call, as it does
/// one that names no pointer, and the kernel answers it.
#[tokio::test]
async fn a_clone3_that_linux_fails_before_it_uses_its_pointers_is_not_refused() {
    // A thread that does not share signal handlers is EINVAL; the array it
    // names is copied first, so Detcore does not decide it from the struct.
    // The flag that uses child_tid is set, and child_tid leads into the copies.
    let scratch = Box::new([0_u8; 4096]);
    let pointer = (arena_rsp(&scratch) - 200) as u64;
    let thread = libc::CLONE_THREAD as u64 | CHILD_SETTID;
    let (injection, injected) = Scenario::new(clone_args(thread, 0, pointer))
        .scratch(scratch)
        .with_set_tid(&[40_001])
        .injection()
        .await;
    issued(
        &injection,
        &injected,
        "flags that Linux refuses, with an array",
    );
    // A struct with a nonzero byte past its 88: E2BIG, with the same pointer.
    let scratch = Box::new([0_u8; 4096]);
    let pointer = (arena_rsp(&scratch) - 200) as u64;
    let (injection, injected) = Scenario::new(clone_args(CHILD_SETTID, SIGCHLD, pointer))
        .scratch(scratch)
        .longer(200, Some(150))
        .injection()
        .await;
    issued(&injection, &injected, "a nonzero byte past the struct");
}

/// A backend that lends an arena of its own stages the copies there, wherever
/// the guest's stack pointer is: a stack pointer too low to stage below is no
/// reason to refuse the call. Only a scratch that starts below the stack
/// pointer (ptrace's) needs the check.
#[tokio::test]
async fn a_clone3_on_a_lent_arena_is_staged_whatever_the_stack_pointer_is() {
    for rsp in [0, 500, RED_ZONE + STRUCT_COPY - 1] {
        let what = format!("a stack pointer of {rsp}");
        let (injection, injected) = Scenario::new(clone_args(0, SIGCHLD, 0))
            .with_lent_arena(rsp)
            .injection()
            .await;
        issued(&injection, &injected, &what);
    }
}

/// What the answer of a call that is not issued without sequentialized threads
/// says it is for.
const NOT_SEQUENTIALIZED: &str = "threads are not sequentialized";

/// `CLONE_VM` with no stack of its own: a child that shares the caller's own
/// stack, as a thread does, and with `CLONE_VFORK` as a vfork does.
const THREAD_ON_THE_CALLERS_STACK: u64 = libc::CLONE_VM as u64;
const VFORK_ON_THE_CALLERS_STACK: u64 = (libc::CLONE_VFORK | libc::CLONE_VM) as u64;

/// A sibling thread that rewrites the exit signal of the staged struct.
fn rewrite_the_exit_signal() -> Tamper {
    Tamper::Struct(32, (libc::SIGUSR1 as u64).to_ne_bytes().to_vec())
}

/// A `vfork` with a stack of its own: its child does not run on the copies, and
/// its parent gives its turn up before the call, so that of the calls a
/// sequentialized run issues from the stack this is the one whose copies are
/// read back after it, as a check on the scheduler's vfork barrier
/// ([`Detcore::inject_clone3`]).
fn vfork_on_a_stack_of_its_own() -> [u8; ARGS_SIZE] {
    with_child_stack(
        clone_args((libc::CLONE_VFORK | libc::CLONE_VM) as u64, SIGCHLD, 0),
        CHILD_STACK,
        CHILD_STACK_SIZE,
    )
}

/// A call whose copies are staged on the caller's own stack, as ptrace stages
/// them, with a sibling that rewrites them.
fn call_with_copies_on_the_stack(flags: u64, sequentialized: bool) -> Scenario {
    let readable = libc::PROT_READ | libc::PROT_WRITE;
    let scenario = Scenario::new(clone_args(flags, SIGCHLD, 0))
        .host_maps()
        .stack_in_pages([readable, readable], 1000)
        .tamper(rewrite_the_exit_signal());
    if sequentialized {
        scenario.sequentialized()
    } else {
        scenario.unsequentialized()
    }
}

/// A call whose copies are staged in an arena that the backend lends, as
/// KVM's are, with a sibling that rewrites them.
fn call_with_copies_in_an_arena(flags: u64) -> Scenario {
    Scenario::new(clone_args(flags, SIGCHLD, 0))
        .with_lent_arena(0x7ffe_0000_0000)
        .tamper(rewrite_the_exit_signal())
}

/// A child that shares the caller's own stack writes below the stack pointer,
/// where ptrace stages the copies, as it runs, so a change of the copies after
/// a call that created it cannot be told from a sibling's store. Where a
/// sibling can run at any time (threads are not sequentialized) no call is
/// issued from the stack, this one included: it is answered ENOSYS before
/// anything is written to the stack, and the reason says why.
#[tokio::test]
async fn a_clone3_whose_child_shares_the_stack_of_the_copies_is_not_issued_where_a_sibling_can_run()
{
    for (what, flags) in [
        ("a vfork", VFORK_ON_THE_CALLERS_STACK),
        ("a thread", THREAD_ON_THE_CALLERS_STACK),
    ] {
        let injection = call_with_copies_on_the_stack(flags, false)
            .backend_result(Ok(4242))
            .inject()
            .await;
        let commits = injection.commits;
        let outcome = injection.outcome.expect("the run goes on");
        let (errno, reason) = unavailable(outcome, &injection.injected, what);
        assert_eq!(errno, Errno::ENOSYS, "{what}");
        assert!(reason.contains(NOT_SEQUENTIALIZED), "{what}: {reason}");
        assert_eq!(commits, 0, "{what}: nothing is written to the stack");
    }
}

/// A call that failed created no child, so a change of the copies is a
/// sibling's, though the child would have shared the stack: it is read back,
/// and the call is refused by name.
#[tokio::test]
async fn a_failed_clone3_whose_child_would_have_shared_the_stack_of_the_copies_is_read_back() {
    let injection = call_with_copies_on_the_stack(VFORK_ON_THE_CALLERS_STACK, true)
        .backend_result(Err(Errno::EAGAIN))
        .inject()
        .await;
    let (errno, reason) = refused_after_running(injection, "a failed vfork");
    assert_eq!(errno, Errno::ENOMEM);
    assert!(
        reason.contains("its copy of the struct changed"),
        "{reason}"
    );
}

/// On a backend that lends an arena the child does not reach the copies,
/// whatever stack it shares: a change of the copies of a vfork (the call that is
/// read back) is a sibling's, and is read back, though the child would share the
/// caller's own stack.
#[tokio::test]
async fn a_clone3_on_a_lent_arena_is_read_back_whatever_its_child_shares() {
    // A task created: the run ends by policy.
    let injection = call_with_copies_in_an_arena(VFORK_ON_THE_CALLERS_STACK)
        .backend_result(Ok(4242))
        .inject()
        .await;
    assert!(injection.outcome.is_none(), "{:?}", injection.outcome);
    let reason = injection.policy_refusal.expect("the run ends by policy");
    assert!(reason.contains("created task 4242"), "{reason}");
    assert!(
        reason.contains("its copy of the struct changed"),
        "{reason}"
    );
    // A call that failed: refused by name.
    let injection = call_with_copies_in_an_arena(VFORK_ON_THE_CALLERS_STACK)
        .backend_result(Err(Errno::EAGAIN))
        .inject()
        .await;
    let (errno, reason) = refused_after_running(injection, "a failed vfork on an arena");
    assert_eq!(errno, Errno::ENOMEM);
    assert!(
        reason.contains("its copy of the struct changed"),
        "{reason}"
    );
}

/// The case that is not looked at: a vfork of a sequentialized run whose child
/// ran on the copies and created a task. After the kernel has read the copies,
/// the child's own writes to the shared stack cannot be told from a sibling's
/// store. Nothing needs reading before that read: with sequentialized threads no
/// sibling runs between the commit of the copies and the kernel's read, since
/// the vfork parent, which gives its turn up, waits in the scheduler's vfork
/// barrier, which commits no turn until the child has registered, and the child
/// is created after the kernel's read.
#[tokio::test]
async fn a_vfork_of_a_sequentialized_run_on_the_callers_stack_is_not_read_back() {
    let injection = call_with_copies_on_the_stack(VFORK_ON_THE_CALLERS_STACK, true)
        .backend_result(Ok(4242))
        .inject()
        .await;
    assert!(
        matches!(&injection.outcome, Some(CloneInjection::Ran(Ok(4242)))),
        "{:?}",
        injection.outcome
    );
    assert!(injection.policy_refusal.is_none());
}

/// Two shared mappings that the maps file does not name by a file (device
/// 00:00, inode 0) have no identity to compare, so they are not shown to be one
/// memory: a pointer into one of them is not an alias of the copies in the
/// other. Shared mappings of the same named file still are.
#[test]
fn shared_mappings_that_name_no_file_are_not_one_memory() {
    let maps = "\
7f0000000000-7f0000002000 rw-s 00000000 00:00 0
7f0000010000-7f0000012000 rw-s 00000000 00:00 0
7f0000020000-7f0000022000 rw-s 00000000 00:01 4242       /memfd:clone3 (deleted)
7f0000030000-7f0000032000 rw-s 00000000 00:01 4242       /memfd:clone3 (deleted)
";
    let window = 0x7f0000000800..0x7f0000000a80;
    assert!(mapping_alias(maps, &window, &child_tid_at(0x7f0000010a00)).is_none());
    let window = 0x7f0000020800..0x7f0000020a80;
    assert!(mapping_alias(maps, &window, &child_tid_at(0x7f0000030a00)).is_some());
}

/// What the ptrace backend's stack scratch checks out below the guest's stack
/// pointer before it hands one out: the 128 bytes of the red zone it skips and
/// 896 bytes of capacity (`StackToken::acquire`,
/// reverie-ptrace/src/stack_frames.rs). A stack pointer below the sum aborts
/// the task there, whatever the copies of a call would take.
const SCRATCH_WINDOW: usize = 128 + 896;

/// A stack pointer that leaves room for the copies but not for the whole window
/// of the ptrace backend's stack scratch is refused by name, as one that leaves
/// no room for them is: `Guest::stack` cannot fail, so a checkout that finds
/// too little room below the stack pointer ends the task.
#[tokio::test]
async fn a_clone3_whose_stack_pointer_is_inside_the_scratch_window_is_refused_by_name() {
    let array: &[libc::pid_t] = &[40_001];
    for (what, rsp, entries) in [
        (
            "room for the copies of a struct and an array, and no more",
            RED_ZONE + STRUCT_COPY + ARRAY_COPY,
            Some(array),
        ),
        ("a stack pointer of 900", 900, None),
        ("a byte short of the window", SCRATCH_WINDOW - 1, None),
    ] {
        let scenario = || {
            Scenario::new(clone_args(0, SIGCHLD, 0))
                .host_maps()
                .stack_pointer(rsp)
                .with_set_tid_if(entries)
        };
        let (injection, injected) = scenario().injection().await;
        let (errno, reason) = refusal(injection, &injected, what);
        assert_eq!(errno, Errno::ENOMEM, "{what}");
        assert!(reason.contains(STACK_TOO_LOW), "{what}: {reason}");
        assert_answered(&scenario().run().await, Errno::ENOMEM, what);
    }
}

/// What Linux says first is the call's answer, not the refusal of a reused id:
/// where the call fails before it acts on `set_tid`, for a nonzero byte past
/// the 88 bytes of its struct (E2BIG) or for flags that it refuses (EINVAL),
/// no id of the array is asked about, even where the array names an id that an
/// earlier task had (`copy_struct_from_user`, `copy_clone_args_from_user`,
/// `clone3_args_valid` and `copy_process`, kernel/fork.c). The call goes on to
/// the kernel, or is answered E2BIG from the one read where its tail is past
/// what Detcore stages. A call with nothing wrong is refused for the reused id
/// as before.
#[tokio::test]
async fn a_reused_id_does_not_hide_the_error_linux_gives_first() {
    const REUSED: libc::pid_t = 40_001;
    // CLONE_NEWNS with CLONE_FS: EINVAL, whatever the array names.
    let refused_flags = libc::CLONE_NEWNS as u64 | libc::CLONE_FS as u64;
    // What the guest passes, the length of its struct and where its one nonzero
    // byte past the 88 is, the answer of the backend (the kernel), and whether
    // Detcore answers the call itself.
    for (what, asked, longer, kernel_answer, answered_here) in [
        (
            "a nonzero byte at 150 of 200",
            clone_args(0, SIGCHLD, 0),
            Some((200, Some(150))),
            Errno::E2BIG,
            false,
        ),
        (
            "a nonzero byte at 599 of 600",
            clone_args(0, SIGCHLD, 0),
            Some((600, Some(599))),
            Errno::E2BIG,
            true,
        ),
        (
            "flags that Linux refuses",
            clone_args(refused_flags, SIGCHLD, 0),
            None,
            Errno::EINVAL,
            false,
        ),
    ] {
        let mut scenario = Scenario::new(asked)
            .with_set_tid(&[REUSED])
            .reusing(&[REUSED])
            .backend_result(Err(kernel_answer));
        if let Some((size, nonzero_at)) = longer {
            scenario = scenario.longer(size, nonzero_at);
        }
        let run = scenario.run().await;
        assert!(
            run.checked_ids.is_empty(),
            "{what}: Detcore asked about ids {:?}",
            run.checked_ids
        );
        assert!(
            matches!(&run.result, Err(Error::Errno(got)) if *got == kernel_answer),
            "{what}: {:?}",
            run.result
        );
        assert_eq!(
            run.injected.len(),
            usize::from(!answered_here),
            "{what}: the calls the backend received"
        );
    }
    // Control: nothing is wrong with this call, so the reused id is refused, and
    // is the one that was asked about.
    let run = Scenario::new(clone_args(0, SIGCHLD, 0))
        .with_set_tid(&[REUSED])
        .reusing(&[REUSED])
        .run()
        .await;
    assert_eq!(run.checked_ids, [REUSED]);
    assert!(
        matches!(&run.result, Err(Error::Errno(Errno::EEXIST))),
        "{:?}",
        run.result
    );
    assert!(run.injected.is_empty());
}

/// What Linux says first is the call's answer for a stack that it refuses too,
/// and no flag is wrong in these calls: a stack address with no size, a size
/// with no address, and a range that wraps the address space are EINVAL from
/// `clone3_args_valid` (`clone3_stack_valid`, kernel/fork.c), after the array
/// was copied and before any id of it is used, so an id that an earlier task
/// had is not asked about. The call goes on to the kernel, which answers it.
/// A stack of its own that Linux takes, with the same id, is refused for the
/// id. This is a test apart from the one of the flags above, so that a change
/// of the stack part of the check alone fails this one alone.
#[tokio::test]
async fn a_reused_id_does_not_hide_a_stack_error_linux_gives_first() {
    const REUSED: libc::pid_t = 40_001;
    let process = clone_args(0, SIGCHLD, 0);
    for (what, asked) in [
        (
            "a stack address with no size",
            with_child_stack(process, CHILD_STACK, 0),
        ),
        (
            "a stack size with no address",
            with_child_stack(process, 0, CHILD_STACK_SIZE),
        ),
        (
            "a stack range that wraps the address space",
            with_child_stack(process, u64::MAX - 0xfff, 0x2000),
        ),
    ] {
        let run = Scenario::new(asked)
            .with_set_tid(&[REUSED])
            .reusing(&[REUSED])
            .backend_result(Err(Errno::EINVAL))
            .run()
            .await;
        assert!(
            run.checked_ids.is_empty(),
            "{what}: Detcore asked about ids {:?}",
            run.checked_ids
        );
        assert!(
            matches!(&run.result, Err(Error::Errno(Errno::EINVAL))),
            "{what}: {:?}",
            run.result
        );
        assert_eq!(
            run.injected.len(),
            1,
            "{what}: the calls the backend received"
        );
    }
    // Control: a stack that Linux takes does not stop the refusal of the id.
    let run = Scenario::new(with_child_stack(process, CHILD_STACK, CHILD_STACK_SIZE))
        .with_set_tid(&[REUSED])
        .reusing(&[REUSED])
        .run()
        .await;
    assert_eq!(run.checked_ids, [REUSED]);
    assert!(
        matches!(&run.result, Err(Error::Errno(Errno::EEXIST))),
        "{:?}",
        run.result
    );
    assert!(run.injected.is_empty());
}

/// What a refusal of an array that Detcore could not read says.
const UNREAD_ARRAY: &str = "its set_tid array cannot be read with the guest's own access";

/// A `set_tid` array that Detcore could not read with the guest's own access,
/// with no fault proved (a page mapped writable, not readable), may still be
/// read by the kernel, which would take ids from memory that Detcore never saw
/// and that a sibling thread can change. Whatever the caller's privilege or
/// namespace, such a call is refused by name before it is issued, by the
/// injection and by the whole handler, unless Linux fails it before it reads
/// the array. Linux copies the array after the size, tail, shape and
/// exit-signal checks of `copy_clone_args_from_user` and before it tests the
/// flags and the stack (kernel/fork.c at v7.1.3: the copy at 2926, then
/// `clone3_args_valid` at 3022 and, for `CLONE_THREAD` without `CLONE_SIGHAND`,
/// `copy_process` at 1996), so a call that fails only by its flags has had its
/// array read, and a fault there is EFAULT, not EINVAL: such a call is refused
/// too. (A backend that implements no `set_tid` answers a call that names one
/// by a refusal of its own before it reads the array, as the KVM executor's
/// `read_clone3` does; only Detcore's refusal gives the guest Linux's EFAULT
/// there.) The handler refuses it first, before the bookkeeping of a child
/// begins, so that the refusal the injection makes afterwards, which gives the
/// guest the same answer, is not taken for it.
#[tokio::test]
async fn a_set_tid_array_the_kernel_may_read_and_detcore_could_not_is_refused_by_name() {
    let pages = Pages::new(libc::PROT_NONE, libc::PROT_NONE);
    let named = |flags: u64, entries: u64| {
        with_word(
            with_word(clone_args(flags, SIGCHLD, 0), SET_TID, pages.base as u64),
            SET_TID_SIZE,
            entries,
        )
    };
    for (what, asked) in [
        ("one entry", named(0, 1)),
        ("two entries with CLONE_NEWPID", named(NEWPID, 2)),
        // A single entry with CLONE_NEWPID names no id of Hermit's namespace,
        // so the handler's checks of the entries would let it go on if the
        // array were readable: it is refused before them, and the injection
        // still must not issue the guest's own array.
        ("one entry with CLONE_NEWPID", named(NEWPID, 1)),
        // The flags and the stack are tested after the array is copied, so
        // these calls had their array read: a call that fails only by them is
        // refused for an array that Detcore could not read, as a valid call is.
        (
            "CLONE_THREAD without CLONE_SIGHAND",
            named(libc::CLONE_THREAD as u64, 1),
        ),
        (
            "CLONE_NEWNS with CLONE_FS",
            named(libc::CLONE_NEWNS as u64 | libc::CLONE_FS as u64, 1),
        ),
        ("CLONE_DETACHED", named(libc::CLONE_DETACHED as u64, 1)),
        (
            "a stack address and no size",
            with_word(named(0, 1), STACK, CHILD_STACK),
        ),
    ] {
        let (injection, injected) = Scenario::new(asked).injection().await;
        let (errno, reason) = refusal(injection, &injected, what);
        assert_eq!(errno, Errno::EFAULT, "{what}");
        assert!(reason.contains(UNREAD_ARRAY), "{what}: {reason}");
        let run = Scenario::new(asked).run().await;
        assert_answered(&run, Errno::EFAULT, what);
        assert!(
            !run.bookkeeping_begun,
            "{what}: refused after the bookkeeping of a child began"
        );
    }
    // Linux fails these before it reads the array, so nothing is refused for it:
    // the backend receives the call.
    for (what, asked, longer) in [
        (
            "a nonzero byte past the struct",
            named(0, 1),
            Some((200, Some(150))),
        ),
        ("more entries than PID namespaces nest", named(0, 33), None),
    ] {
        let mut scenario = Scenario::new(asked);
        if let Some((size, nonzero_at)) = longer {
            scenario = scenario.longer(size, nonzero_at);
        }
        let (injection, injected) = scenario.injection().await;
        assert!(
            matches!(injection, CloneInjection::Ran(_)),
            "{what}: {injection:?}"
        );
        assert_eq!(injected.len(), 1, "{what}");
    }
}

/// A struct longer than the 88 bytes Linux knows is taken in the kernel's own
/// order (`copy_struct_from_user`): the tail past the 88 is scanned from its
/// start for a nonzero byte (`check_zeroed_user`, which faults by pages), and
/// only then are the first 88 bytes copied. A nonzero byte that comes before the
/// first fault is E2BIG, whatever lies after it, a fault in the first 88 bytes
/// included; a fault first is EFAULT. Only bytes that the guest's own access
/// reads decide it.
#[test]
fn a_struct_that_cannot_be_read_whole_gives_the_error_linux_gives_first() {
    let readable = libc::PROT_READ | libc::PROT_WRITE;
    let memory = LocalMemory::new();
    let mut writer = LocalMemory::new();
    let host = FaultWitness::HostMaps(std::process::id() as i32);
    let size = 200;
    // The two pages' protections, how many bytes before their boundary the
    // struct starts, where its one nonzero byte is, and whether Linux answers
    // E2BIG (otherwise EFAULT, or unreadable where nothing proves the fault).
    for (what, protections, before, nonzero_at, e2big) in [
        (
            "a nonzero byte of the tail before the fault",
            [readable, libc::PROT_NONE],
            100,
            Some(95),
            true,
        ),
        (
            "the last readable byte is the nonzero one",
            [readable, libc::PROT_NONE],
            100,
            Some(99),
            true,
        ),
        (
            "only zeros before the fault",
            [readable, libc::PROT_NONE],
            100,
            None,
            false,
        ),
        (
            "a nonzero byte of the tail, and a head that faults",
            [libc::PROT_NONE, readable],
            40,
            Some(150),
            true,
        ),
        (
            "a tail of zeros, and a head that faults",
            [libc::PROT_NONE, readable],
            40,
            None,
            false,
        ),
    ] {
        let pages = Pages::new(protections[0], protections[1]);
        let at = pages.base + PAGE - before;
        let mut bytes = vec![0_u8; size];
        if let Some(offset) = nonzero_at {
            bytes[offset] = 0xff;
        }
        // Only the readable part of the struct can be stored.
        let (from, to) = if protections[0] == readable {
            (0, before)
        } else {
            (before, size)
        };
        writer
            .write_exact(
                AddrMut::<u8>::from_raw(at + from).unwrap(),
                &bytes[from..to],
            )
            .unwrap();
        let call = syscalls::Clone3::new()
            .with_args(AddrMut::from_raw(at))
            .with_size(size);
        for (witness, proved) in [(FaultWitness::Unproven, false), (host, true)] {
            let read = read_clone_args(&memory, witness, &call);
            if e2big {
                assert_eq!(read, Clone3Read::Refused(Errno::E2BIG), "{what}");
            } else if proved {
                assert_eq!(read, Clone3Read::Refused(Errno::EFAULT), "{what}");
            } else {
                assert!(
                    matches!(read, Clone3Read::Unreadable { .. }),
                    "{what}: {read:?}"
                );
            }
        }
    }
}

/// The whole of the staged struct is read back after a call that is read back (a
/// vfork's), not the first 88 bytes of it: a kernel output that a mapping
/// installed after the check redirects into the staged region beyond the struct
/// would be undone by the restore unseen. A call that failed is refused by name,
/// and one that created a task ends the run by policy.
#[tokio::test]
async fn a_change_anywhere_in_the_staged_struct_is_seen() {
    for (what, offset) in [
        ("the first byte past the 88 of the struct", ARGS_SIZE),
        ("the middle of what is staged", STRUCT_COPY / 2),
        ("the last byte staged", STRUCT_COPY - 1),
    ] {
        let scenario = |result: Result<i64, Errno>| {
            Scenario::new(vfork_on_a_stack_of_its_own())
                .tamper(Tamper::Struct(offset, vec![0x5a]))
                .backend_result(result)
        };
        let injection = scenario(Err(Errno::EAGAIN)).inject().await;
        let (errno, reason) = refused_after_running(injection, what);
        assert_eq!(errno, Errno::ENOMEM, "{what}");
        assert!(
            reason.contains("its copy of the struct changed"),
            "{what}: {reason}"
        );
        let injection = scenario(Ok(4242)).inject().await;
        assert!(
            injection.outcome.is_none(),
            "{what}: {:?}",
            injection.outcome
        );
        let reason = injection.policy_refusal.expect("the run ends by policy");
        assert!(reason.contains("created task 4242"), "{what}: {reason}");
        assert!(
            reason.contains("its copy of the struct changed"),
            "{what}: {reason}"
        );
    }
}

/// What the end of a run for a lost restore says.
const PUT_BACK: &str = "could not put back";

/// The guest's bytes under the copies are put back after the call, and where
/// that fails the run ends by policy, by name: the guest would go on with a
/// stack that is not as it was. Here no read-back looks at the copies
/// (sequentialized threads, no vfork), so the restore is what finds the page
/// that became inaccessible once the kernel had read the call.
#[tokio::test]
async fn a_clone3_whose_staged_bytes_cannot_be_put_back_ends_the_run_by_policy() {
    let readable = libc::PROT_READ | libc::PROT_WRITE;
    for (what, result) in [
        ("a call that failed", Err(Errno::EAGAIN)),
        ("a call that created a task", Ok(4242)),
    ] {
        let injection = Scenario::new(clone_args(0, SIGCHLD, 0))
            .host_maps()
            .sequentialized()
            .stack_in_pages([readable, readable], 1000)
            .tamper(Tamper::UnmapAfterRead)
            .backend_result(result)
            .inject()
            .await;
        assert!(
            injection.outcome.is_none(),
            "{what}: the run went on: {:?}",
            injection.outcome
        );
        let reason = injection.policy_refusal.expect("the run ends by policy");
        assert!(reason.contains(PUT_BACK), "{what}: {reason}");
    }
}

/// A copy that read back as changed is not written over by the restore: what a
/// store there put is left as it is, and the call is refused by name as
/// before. Only a vfork is read back (as a check on the scheduler's vfork
/// barrier), since with sequentialized threads no sibling runs while any other
/// call does.
#[tokio::test]
async fn a_copy_that_a_sibling_changed_is_not_written_over_by_the_restore() {
    const FILL: u8 = 0xa5;
    const STORE: u8 = 0xee;
    let scratch = Box::new([FILL; 4096]);
    let (base, rsp) = (scratch.as_ptr() as usize, arena_rsp(&scratch));
    // The struct's copy lies from 640 to 128 bytes below the stack pointer.
    let copy_at = rsp - RED_ZONE - STRUCT_COPY - base;
    let injection = Scenario::new(vfork_on_a_stack_of_its_own())
        .scratch(scratch)
        .tamper(Tamper::Struct(0, vec![STORE; 8]))
        .backend_result(Err(Errno::EAGAIN))
        .inject()
        .await;
    let left = injection.scratch.clone();
    let (errno, reason) = refused_after_running(injection, "a changed copy");
    assert_eq!(errno, Errno::ENOMEM);
    assert!(
        reason.contains("its copy of the struct changed"),
        "{reason}"
    );
    assert_eq!(
        left[copy_at..copy_at + 8],
        [STORE; 8],
        "the sibling's store was written over by the restore"
    );
}

/// A child that does not share the caller's memory gets a private copy of it
/// with the staged copies where the guest's own bytes were. While the call runs
/// its creator's thread state holds those bytes, and the addresses they lie at,
/// for the child to put back before it runs; once the call returns it holds
/// nothing. A child that shares the memory needs none, and nor does a call whose
/// copies are in an arena that the backend lends.
#[tokio::test]
async fn a_child_with_private_memory_is_left_the_guests_bytes_under_the_copies() {
    const FILL: u8 = 0xa5;
    let array: &[libc::pid_t] = &[40_001];
    let vm = libc::CLONE_VM as u64;
    let thread_on_a_stack = with_word(
        with_word(clone_args(vm, SIGCHLD, 0), STACK, 0x7000),
        STACK_SIZE,
        0x1000,
    );
    // What the guest passes, whether it has an array, whether the copies are on
    // the guest's own stack (ptrace's) or in a lent arena, and how many regions
    // of the guest's bytes the child is left.
    for (what, asked, entries, own_stack, regions) in [
        ("a fork", clone_args(0, SIGCHLD, 0), None, true, 1),
        (
            "a fork with an array",
            clone_args(0, SIGCHLD, 0),
            Some(array),
            true,
            2,
        ),
        (
            "a thread on a stack of its own",
            thread_on_a_stack,
            None,
            true,
            0,
        ),
        (
            "a fork whose copies are in a lent arena",
            clone_args(0, SIGCHLD, 0),
            None,
            false,
            0,
        ),
    ] {
        let scenario = Scenario::new(asked)
            .scratch_filled(FILL)
            .with_set_tid_if(entries)
            .backend_result(Ok(4242));
        let scenario = if own_stack {
            scenario.host_maps()
        } else {
            scenario.with_lent_arena(0x7ffe_0000_0000)
        };
        let injection = scenario.inject().await;
        assert!(
            matches!(&injection.outcome, Some(CloneInjection::Ran(Ok(4242)))),
            "{what}: {:?}",
            injection.outcome
        );
        let [call] = injection.injected.as_slice() else {
            panic!(
                "{what}: the backend received {} calls",
                injection.injected.len()
            );
        };
        match &call.under {
            None => assert_eq!(regions, 0, "{what}: nothing was left for the child"),
            Some(under) => {
                assert_eq!(under.len(), regions, "{what}: the regions left");
                assert_eq!(
                    under[0],
                    (call.address, vec![FILL; STRUCT_COPY]),
                    "{what}: the guest's bytes under the struct's copy"
                );
                if let Some((address, _)) = &call.set_tid {
                    assert_eq!(
                        under[1],
                        (*address, vec![FILL; ARRAY_COPY]),
                        "{what}: the guest's bytes under the array's copy"
                    );
                }
            }
        }
        assert!(
            injection.under_after.is_none(),
            "{what}: left in the thread state after the call"
        );
    }
}

/// What a child with private memory does first: it puts back the guest's bytes
/// under the copies that its creator left it, before it runs, and where a write
/// fails the run ends by policy, by name.
#[tokio::test]
async fn a_child_puts_back_the_guests_bytes_under_the_copies_before_it_runs() {
    let scenario = Scenario::new(clone_args(0, SIGCHLD, 0));
    let world = scenario.world().await;
    let tool = Detcore::new(Tid::from_raw(world.process.as_raw()), &world.config);
    let (mut guest, _) = scenario.guest(&world);
    // The child's memory holds the staged bytes where the guest's were.
    let mut region = Box::new([0x11_u8; 64]);
    let at = region.as_mut_ptr() as usize;
    guest.thread.staged_clone3_under = Some(vec![(at, vec![0xa5; 64])]);
    tool.restore_under_staged_clone3(&mut guest).await;
    assert_eq!(
        std::hint::black_box(&region).to_vec(),
        vec![0xa5; 64],
        "the guest's bytes are put back"
    );
    assert!(guest.thread.staged_clone3_under.is_none());
    // A creator that left nothing changes nothing.
    tool.restore_under_staged_clone3(&mut guest).await;
    assert_eq!(std::hint::black_box(&region).to_vec(), vec![0xa5; 64]);
    // A write that fails ends the run by policy, by name.
    guest.thread.staged_clone3_under = Some(vec![(0x1000, vec![0xa5; 64])]);
    let ended = std::panic::AssertUnwindSafe(tool.restore_under_staged_clone3(&mut guest))
        .catch_unwind()
        .await;
    match ended {
        Err(payload) => {
            let refused = payload
                .downcast::<PolicyRefused>()
                .expect("the run ends by policy");
            assert!(refused.0.contains(PUT_BACK), "{}", refused.0);
        }
        Ok(()) => panic!("the run went on with a stack that is not as it was"),
    }
}

/// The reserved-input page as memory of this process, so that a struct or an
/// array that a guest passes in it can be read, as it can in a guest, where the
/// page is mapped. Mapped once, at its fixed address; each test writes at
/// offsets of its own.
fn the_page_as_memory() -> u64 {
    static MAPPED: std::sync::Once = std::sync::Once::new();
    let base = reverie::reserved_input::RESERVED_INPUT_BASE;
    MAPPED.call_once(|| {
        // SAFETY: an anonymous mapping at an address that nothing is mapped at
        // (`MAP_FIXED_NOREPLACE` fails where something is).
        let at = unsafe {
            libc::mmap(
                base as *mut libc::c_void,
                PAGE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED_NOREPLACE,
                -1,
                0,
            )
        };
        assert_eq!(
            at as u64, base,
            "the page's address is free in this process"
        );
    });
    base
}

/// `bytes`, written into the page at `offset`: their address there.
fn put_in_the_page(offset: usize, bytes: &[u8]) -> u64 {
    assert!(offset + bytes.len() <= PAGE, "inside the page");
    let address = the_page_as_memory() + offset as u64;
    // SAFETY: the page is mapped readable and writable, and the range lies in it.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), address as *mut u8, bytes.len());
    }
    address
}

/// A run that chooses the guest's IDs, on a backend with the reserved-input
/// page, plans the call itself (`plan_clone_id`, with the guest this process,
/// so that the PID namespace and the seccomp filters it reads are real), and
/// the handler issues what it planned from the page: the one call the page is
/// given is the struct that was read, with the array that names the ID the
/// plan chose, both in the page. Neither the guest's struct nor its stack is
/// touched, so a sibling's store into the struct reaches nothing. The page's
/// answer is the guest's.
#[tokio::test]
async fn a_chosen_id_run_with_the_page_issues_the_clone3_from_it() {
    let asked = clone_args(0, SIGCHLD, 0);
    let stores = clone_args(0, libc::SIGUSR1 as u64, 0x1000);
    let run = Scenario::new(asked)
        .planned_here()
        .sibling_stores(stores)
        .chosen_ids()
        .sequentialized()
        .with_page(&[Err(Errno::EAGAIN)])
        .run()
        .await;
    assert!(
        matches!(&run.result, Err(Error::Errno(Errno::EAGAIN))),
        "{:?}",
        run.result
    );
    assert_not_issued(&run.injected, "a call from the guest's memory");
    assert_eq!(
        (run.checkouts, run.commit_attempts),
        (0, 0),
        "the guest's stack was borrowed"
    );
    let [call] = run.page_calls.as_slice() else {
        panic!("the page issued {} calls", run.page_calls.len());
    };
    assert_eq!(call.bytes[..SET_TID], asked[..SET_TID]);
    assert_eq!(word_at(&call.bytes, SET_TID_SIZE), 1);
    assert_eq!(call.entries, [5001], "the ID the plan chose");
    assert!(in_the_page(call.address as u64), "{:#x}", call.address);
    assert!(in_the_page(word_at(&call.bytes, SET_TID)));
    assert_ne!(call.address, run.address, "the guest's own struct");
}

/// The page route does not depend on sequentialized threads: a run that chooses
/// the guest's IDs without them (`--no-namespace` alone does not refuse
/// `--no-sequentialize-threads`) issues the same call from the page, and borrows
/// no more of the guest's stack than a sequentialized run does, since a call in
/// the page has no copy to stage or read back.
#[tokio::test]
async fn a_chosen_id_run_without_sequentialized_threads_issues_the_clone3_from_the_page_too() {
    let asked = clone_args(0, SIGCHLD, 0);
    let stores = clone_args(0, libc::SIGUSR1 as u64, 0x1000);
    let run = Scenario::new(asked)
        .unsequentialized()
        .planned_here()
        .sibling_stores(stores)
        .chosen_ids()
        .with_page(&[Err(Errno::EAGAIN)])
        .run()
        .await;
    assert!(
        matches!(&run.result, Err(Error::Errno(Errno::EAGAIN))),
        "{:?}",
        run.result
    );
    assert_not_issued(&run.injected, "a call from the guest's memory");
    assert_eq!(
        (run.checkouts, run.commit_attempts),
        (0, 0),
        "the guest's stack was borrowed"
    );
    let [call] = run.page_calls.as_slice() else {
        panic!("the page issued {} calls", run.page_calls.len());
    };
    assert_eq!(call.bytes[..SET_TID], asked[..SET_TID]);
    assert_eq!(call.entries, [5001], "the ID the plan chose");
    assert!(in_the_page(call.address as u64), "{:#x}", call.address);
}

/// The same run answers ENOSYS for a call that stays on the stack beside the
/// page: the page cannot hold it (an earlier call left it exposed), so it would
/// be issued from copies in guest memory, which no read after the call can
/// vouch for where a sibling can run. Nothing is issued from the guest's
/// memory, nothing is written to its stack, and the page issues nothing.
#[tokio::test]
async fn a_chosen_id_run_without_sequentialized_threads_answers_enosys_for_a_call_the_page_cannot_hold()
 {
    let asked = clone_args(0, SIGCHLD, 0);
    let run = Scenario::new(asked)
        .unsequentialized()
        .planned_here()
        .chosen_ids()
        .with_page(&[Err(Errno::EAGAIN)])
        .page_exposed()
        .run()
        .await;
    assert_answered(&run, Errno::ENOSYS, "a call the page cannot hold");
    assert_eq!(
        (run.checkouts, run.commit_attempts),
        (0, 0),
        "the guest's stack was borrowed"
    );
    assert!(
        run.page_calls.is_empty(),
        "{} calls from the page",
        run.page_calls.len()
    );
}

/// A child stack of its own that Linux takes is an address and a size, both
/// set (`clone3_stack_valid`, kernel/fork.c); an address with no size, or a size
/// with no address, is EINVAL. A vfork or a thread on such a stack goes through
/// the handler as the call of any task that does not run on the copies: a
/// thread's is issued once, from a copy of the struct that was read, and not
/// read back; a vfork's, where threads are not sequentialized, is answered
/// ENOSYS with nothing issued. The tests that call the injection alone used to
/// pass an address with no size for the stack, a call the handler answers EINVAL
/// before anything is staged, which is what this test also pins.
#[tokio::test]
async fn a_vfork_or_a_thread_on_a_valid_stack_of_its_own_goes_through_the_handler() {
    let readable = libc::PROT_READ | libc::PROT_WRITE;
    let vfork = (libc::CLONE_VFORK | libc::CLONE_VM) as u64;
    let thread = libc::CLONE_VM as u64;
    for (what, flags) in [("a vfork", vfork), ("a thread", thread)] {
        let no_size = with_word(clone_args(flags, SIGCHLD, 0), STACK, CHILD_STACK);
        assert_answered(
            &Scenario::new(no_size).run().await,
            Errno::EINVAL,
            &format!("{what}, a stack with no size"),
        );
        let no_address = with_word(clone_args(flags, SIGCHLD, 0), STACK_SIZE, CHILD_STACK_SIZE);
        assert_answered(
            &Scenario::new(no_address).run().await,
            Errno::EINVAL,
            &format!("{what}, a size with no stack"),
        );

        let asked = with_child_stack(clone_args(flags, SIGCHLD, 0), CHILD_STACK, CHILD_STACK_SIZE);
        if flags == vfork {
            // The parent of a vfork gives its turn up to the scheduler's vfork
            // barrier before the call, which this double has no scheduler for
            // (the injection-level tests read a vfork back). Where threads are
            // not sequentialized the handler answers the call ENOSYS and issues
            // nothing.
            let run = Scenario::new(asked).unsequentialized().run().await;
            assert_answered(&run, Errno::ENOSYS, what);
            continue;
        }
        let run = Scenario::new(asked).run().await;
        let call = assert_ran(&run, &asked);
        assert_ne!(call.address, run.address, "{what}: the guest's own struct");

        // A thread's call is not read back: a store into its copy is not looked
        // for, and the call is given its result.
        let run = Scenario::new(asked)
            .stack_in_pages([readable, readable], 1000)
            .tamper(rewrite_the_exit_signal())
            .run()
            .await;
        assert_eq!(run.injected.len(), 1, "{what}: the call ran");
        assert!(
            matches!(&run.result, Err(Error::Errno(Errno::EAGAIN))),
            "{what}: {:?}",
            run.result
        );
    }
}
