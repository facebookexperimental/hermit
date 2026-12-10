/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Retained ELF inputs for one ordered exec, followed by actual mapped receipts.
//! Interpreter identity retains the documented subvolume substitution residual:
//! dev+inode+note agreement is not proof of the same object.

mod lookup;

use std::ffi::CString;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use goblin::elf::Elf;
use goblin::elf::header;
use goblin::elf::program_header;
use reverie::Error;
use reverie::Guest;
use reverie::NativeMappedObject;
use reverie::NativeProcessIdentity;
use reverie::PostExecMappingReceipt;
use reverie::ProcessLifecycleEvidence;
use reverie::syscalls::Execveat;
use reverie::syscalls::ReadAddr;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use crate::Detcore;
use crate::parallel_files::LeaseOwner;
use crate::parallel_process::CreationRequest;
use crate::record_or_replay::RecordOrReplay;
use crate::resources::ExternalOpId;
use crate::types::RawInode;

fn refuse(reason: &str) -> Error {
    anyhow::anyhow!("parallel-process-exec-input-{reason}").into()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct Token {
    pub(crate) owner: LeaseOwner,
    pub(crate) operation: ExternalOpId,
    pub(crate) before: NativeProcessIdentity,
    pub(crate) objects: Vec<RawInode>,
    pub(crate) failure: Option<i32>,
}

#[derive(Clone, Debug)]
struct Segment {
    offset: u64,
    address: u64,
    size: u64,
    flags: u32,
}

#[derive(Debug)]
struct Image {
    file: File,
    path: Vec<u8>,
    object: NativeMappedObject,
    superblock: u64,
    digest: Vec<u8>,
    note: Vec<u8>,
    entry: u64,
    phoff: u64,
    phnum: u64,
    phentsize: u64,
    dynamic: bool,
    segments: Vec<Segment>,
    interp: Option<Vec<u8>>,
}

/// Keeps object references and the root lookup anchor alive through exec.
#[derive(Debug)]
pub(crate) struct Proof {
    token: Token,
    root: File,
    cwd: File,
    executable: Option<Image>,
    interpreter: Option<Image>,
}

fn bytes(file: &File) -> Result<Vec<u8>, Error> {
    let n = usize::try_from(file.metadata()?.len()).map_err(|_| refuse("size-unproven"))?;
    let mut bytes = vec![0; n];
    file.read_exact_at(&mut bytes, 0)?;
    Ok(bytes)
}

fn mount_device(file: &File) -> Result<u64, Error> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    let id = info
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .map(str::trim)
        .ok_or_else(|| refuse("mount-id-unavailable"))?;
    let mounts = std::fs::read_to_string("/proc/self/mountinfo")?;
    let mut rows = mounts
        .lines()
        .filter(|line| line.split_whitespace().next() == Some(id));
    let row = rows.next().ok_or_else(|| refuse("mount-not-retained"))?;
    if rows.next().is_some() {
        return Err(refuse("mount-id-ambiguous"));
    }
    let dev = row
        .split_whitespace()
        .nth(2)
        .ok_or_else(|| refuse("mount-device-unavailable"))?;
    let (major, minor) = dev
        .split_once(':')
        .ok_or_else(|| refuse("mount-device-shape"))?;
    Ok(libc::makedev(
        major.parse().map_err(|_| refuse("mount-major-unproven"))?,
        minor.parse().map_err(|_| refuse("mount-minor-unproven"))?,
    ))
}

fn open_rooted(root: &File, path: &[u8]) -> std::io::Result<File> {
    #[repr(C)]
    struct How {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let path = CString::new(path).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    let how = How {
        flags: (libc::O_PATH | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: 0x10 | 0x02, // RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS
    };
    // Linux openat2: anchored root, no /proc magic-link escape. A missing
    // provider or unsupported filesystem refuses; no unconfined fallback.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            path.as_ptr(),
            &how,
            std::mem::size_of::<How>(),
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

/// Classify the anchored reference before anything invokes the object's data
/// open operation. Reopen only that retained regular object, never its pathname.
fn image_file(reference: File) -> Result<File, Error> {
    let metadata = reference.metadata()?;
    if !metadata.is_file() || metadata.mode() & (libc::S_ISUID | libc::S_ISGID) != 0 {
        return Err(refuse("nonregular-or-privileged"));
    }
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::fstatfs(reference.as_raw_fd(), fs.as_mut_ptr()) } != 0
        || !crate::parallel_inputs::ordinary_filesystem(unsafe { fs.assume_init() }.f_type as u64)
    {
        return Err(refuse("filesystem-unproven"));
    }
    // /proc/self/fd resolves this held reference even after rename/unlink.
    // O_NONBLOCK is defensive; a regular inode cannot turn into a FIFO/device.
    // Its identity and mode are checked again before any bytes are read.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(format!("/proc/self/fd/{}", reference.as_raw_fd()))
        .map_err(|error| refuse(&format!("retained-open-unproven: {error}")))?;
    let opened = file.metadata()?;
    if opened.dev() != metadata.dev()
        || opened.ino() != metadata.ino()
        || opened.mode() != metadata.mode()
    {
        return Err(refuse("retained-object-changed"));
    }
    Ok(file)
}

fn image(reference: File) -> Result<Image, Error> {
    let file = image_file(reference)?;
    let metadata = file.metadata()?;
    let xattr = c"security.capability";
    let caps =
        unsafe { libc::fgetxattr(file.as_raw_fd(), xattr.as_ptr(), std::ptr::null_mut(), 0) };
    if caps >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ENODATA) {
        return Err(refuse("file-capability-unproven"));
    }
    let bytes = bytes(&file)?;
    let elf = Elf::parse(&bytes).map_err(|e| refuse(&format!("elf-unproven: {e}")))?;
    if !elf.is_64
        || !elf.little_endian
        || elf.header.e_machine != header::EM_X86_64
        || !matches!(elf.header.e_type, header::ET_EXEC | header::ET_DYN)
    {
        return Err(refuse("elf-shape-unproven"));
    }
    let note = match elf.iter_note_headers(&bytes) {
        Some(notes) => {
            let mut found = None;
            for note in notes {
                let note = note.map_err(|e| refuse(&format!("elf-note-unproven: {e}")))?;
                if note.name == "GNU" && note.n_type == 3 {
                    if found.is_some() {
                        return Err(refuse("duplicate-build-note"));
                    }
                    found = Some(note.desc.to_vec());
                }
            }
            found.unwrap_or_default()
        }
        None => Vec::new(),
    };
    let segments: Vec<_> = elf
        .program_headers
        .iter()
        .filter(|h| h.p_type == program_header::PT_LOAD && h.p_filesz > 0)
        .map(|h| Segment {
            offset: h.p_offset,
            address: h.p_vaddr,
            size: h.p_filesz,
            flags: h.p_flags,
        })
        .collect();
    if segments.is_empty() {
        return Err(refuse("elf-loads-unproven"));
    }
    let result = Image {
        path: std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?
            .as_os_str()
            .as_bytes()
            .to_vec(),
        object: NativeMappedObject {
            device: metadata.dev(),
            inode: metadata.ino(),
        },
        superblock: mount_device(&file)?,
        digest: Sha256::digest(&bytes).to_vec(),
        note,
        entry: elf.entry,
        phoff: elf.header.e_phoff,
        phnum: u64::from(elf.header.e_phnum),
        phentsize: u64::from(elf.header.e_phentsize),
        dynamic: elf.header.e_type == header::ET_DYN,
        segments,
        interp: elf.interpreter.map(|s| s.as_bytes().to_vec()),
        file,
    };
    Ok(result)
}

fn aux(receipt: &PostExecMappingReceipt, kind: u64) -> Result<u64, Error> {
    let mut values = receipt.auxiliary_vector.iter().filter(|(k, _)| *k == kind);
    let value = values
        .next()
        .map(|(_, v)| *v)
        .ok_or_else(|| refuse("auxv-missing"))?;
    if values.next().is_some() {
        return Err(refuse("auxv-duplicate"));
    }
    Ok(value)
}

fn check_segments(image: &Image, bias: u64, receipt: &PostExecMappingReceipt) -> Result<(), Error> {
    if !image.dynamic && bias != 0 {
        return Err(refuse("elf-bias-mismatch"));
    }
    for segment in &image.segments {
        let mut address = bias
            .checked_add(segment.address)
            .ok_or_else(|| refuse("load-overflow"))?;
        let end = address
            .checked_add(segment.size)
            .ok_or_else(|| refuse("load-overflow"))?;
        let mut offset = segment.offset;
        while address < end {
            let mapping = receipt
                .mappings
                .iter()
                .find(|m| m.start <= address && address < m.end)
                .ok_or_else(|| refuse("load-missing"))?;
            let identity = mapping.superblock_device == image.superblock
                && mapping.inode == image.object.inode
                && mapping.path == image.path
                && (image.note.is_empty() || mapping.build_id == image.note);
            if !identity
                || mapping.offset.checked_add(address - mapping.start) != Some(offset)
                || (segment.flags & program_header::PF_X != 0 && mapping.permissions & 4 == 0)
                || (segment.flags & program_header::PF_R != 0 && mapping.permissions & 1 == 0)
            {
                return Err(refuse("alias-or-changed"));
            }
            let count = end.min(mapping.end) - address;
            address += count;
            offset = offset
                .checked_add(count)
                .ok_or_else(|| refuse("load-overflow"))?;
        }
    }
    if Sha256::digest(bytes(&image.file)?).to_vec() != image.digest {
        return Err(refuse("content-changed"));
    }
    Ok(())
}

fn validate(proof: &Proof, receipt: &PostExecMappingReceipt) -> Result<(), Error> {
    if let Some(expected) = proof.token.failure {
        lookup::returned_failure(expected, None).map_err(refuse)?;
        return Err(refuse("failure-only-unexpected-success"));
    }
    let executable = proof
        .executable
        .as_ref()
        .ok_or_else(|| refuse("executable-unproven"))?;
    if receipt.owner.owner != proof.token.before.owner
        || receipt.owner.tid != proof.token.before.tid
        || proof.token.before.exec_epoch.checked_add(1) != Some(receipt.owner.exec_epoch)
        || receipt.executable != executable.object
    {
        return Err(refuse("owner-or-executable-changed"));
    }
    if aux(receipt, libc::AT_SECURE)? != 0
        || aux(receipt, libc::AT_PHNUM)? != executable.phnum
        || aux(receipt, libc::AT_PHENT)? != executable.phentsize
    {
        return Err(refuse("auxv-layout-or-privilege"));
    }
    let entry = aux(receipt, libc::AT_ENTRY)?;
    let bias = entry
        .checked_sub(executable.entry)
        .ok_or_else(|| refuse("entry-unproven"))?;
    let phdr_end = executable
        .phnum
        .checked_mul(executable.phentsize)
        .and_then(|size| executable.phoff.checked_add(size))
        .filter(|end| *end > executable.phoff)
        .ok_or_else(|| refuse("phdr-overflow-or-empty"))?;
    let phdr = executable
        .segments
        .iter()
        .find(|s| {
            s.offset <= executable.phoff
                && s.offset
                    .checked_add(s.size)
                    .is_some_and(|end| phdr_end <= end)
        })
        .ok_or_else(|| refuse("phdr-not-loaded"))?;
    if bias
        .checked_add(phdr.address)
        .and_then(|a| a.checked_add(executable.phoff - phdr.offset))
        != Some(aux(receipt, libc::AT_PHDR)?)
    {
        return Err(refuse("phdr-mismatch"));
    }
    check_segments(executable, bias, receipt)?;
    let base = aux(receipt, libc::AT_BASE)?;
    let expected_ip = match &proof.interpreter {
        None if base == 0 => entry,
        Some(interpreter) if interpreter.dynamic && base != 0 => {
            check_segments(interpreter, base, receipt)?;
            base.checked_add(interpreter.entry)
                .ok_or_else(|| refuse("interpreter-entry-overflow"))?
        }
        _ => return Err(refuse("interpreter-layout-unproven")),
    };
    if receipt.instruction_pointer != expected_ip || receipt.stack_pointer == 0 {
        return Err(refuse("entry-register-mismatch"));
    }
    for mapping in &receipt.mappings {
        if !std::iter::once(executable)
            .chain(proof.interpreter.iter())
            .any(|image| {
                mapping.superblock_device == image.superblock
                    && mapping.inode == image.object.inode
                    && mapping.path == image.path
                    && (image.note.is_empty() || mapping.build_id == image.note)
            })
        {
            return Err(refuse("unexpected-file-mapping"));
        }
    }
    // The retained root must remain the same live opened directory.
    if !proof.root.metadata()?.is_dir() || !proof.cwd.metadata()?.is_dir() {
        return Err(refuse("root-not-retained"));
    }
    Ok(())
}

pub(crate) async fn prepare<G, T>(guest: &mut G, call: Execveat) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if !guest.config().parallel_owned_files() {
        return Ok(());
    }
    let state = guest.thread_state();
    if state.parallel_exec.is_some()
        || state.nested_pid_namespace
        || state.detpid != Some(state.dettid)
        || call.dirfd() != libc::AT_FDCWD
        || call.flags() != 0
    {
        return Err(refuse("shape-unproven"));
    }
    let before = crate::parallel_process::snapshot(guest)?.owner;
    let owner = LeaseOwner::from_thread_state(state)?;
    let path: PathBuf = call
        .path()
        .ok_or_else(|| refuse("path-unavailable"))?
        .read(&guest.memory())?;
    let proc = PathBuf::from(format!("/proc/{}", guest.tid().as_raw()));
    let root = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(proc.join("root"))?;
    let cwd_file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(proc.join("cwd"))?;
    let path = if path.is_absolute() {
        path
    } else {
        let cwd = std::fs::read_link(proc.join("cwd"))?;
        let root_path = std::fs::read_link(proc.join("root"))?;
        let relative = cwd
            .strip_prefix(&root_path)
            .map_err(|_| refuse("cwd-outside-root"))?;
        let rooted_cwd = Path::new("/").join(relative);
        let lookup_cwd = open_rooted(&root, rooted_cwd.as_os_str().as_bytes())
            .map_err(|_| refuse("cwd-lookup-unproven"))?;
        let held = cwd_file.metadata()?;
        let lookup = lookup_cwd.metadata()?;
        if !held.is_dir()
            || !lookup.is_dir()
            || held.dev() != lookup.dev()
            || held.ino() != lookup.ino()
        {
            return Err(refuse("cwd-lookup-changed"));
        }
        rooted_cwd.join(path)
    };
    let mut failure = None;
    let mut lookup_image = |path: &[u8]| -> Result<Option<Image>, Error> {
        match open_rooted(&root, path) {
            Ok(file) => image(file).map(Some),
            Err(error) => match lookup::captured_failure(error.raw_os_error()) {
                Some(errno) => {
                    failure = Some(errno);
                    Ok(None)
                }
                None => Err(refuse(&format!(
                    "lookup-unproven: path={:?}: {error}",
                    Path::new(std::ffi::OsStr::from_bytes(path))
                ))),
            },
        }
    };
    let executable = lookup_image(path.as_os_str().as_bytes())?;
    let interpreter = match executable.as_ref().and_then(|image| image.interp.as_ref()) {
        Some(path) => lookup_image(path)?,
        None => None,
    };
    if interpreter
        .as_ref()
        .is_some_and(|image| image.interp.is_some() || !image.dynamic)
    {
        return Err(refuse("interpreter-shape-unproven"));
    }
    let token = Token {
        owner,
        operation: ExternalOpId::new(owner.thread, state.stats.syscall_count),
        before,
        objects: executable
            .iter()
            .chain(interpreter.iter())
            .map(|i| RawInode::new(i.object.device, i.object.inode))
            .collect(),
        failure,
    };
    crate::parallel_process::request(guest, CreationRequest::ExecReserve(token.clone())).await?;
    guest.thread_state_mut().parallel_exec = Some(Arc::new(Proof {
        token,
        root,
        cwd: cwd_file,
        executable,
        interpreter,
    }));
    Ok(())
}

pub(crate) async fn failed<G, T>(
    guest: &mut G,
    errno: reverie::syscalls::Errno,
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if let Some(proof) = guest.thread_state_mut().parallel_exec.take() {
        if let Some(expected) = proof.token.failure {
            lookup::returned_failure(expected, Some(errno.into_raw())).map_err(refuse)?;
        }
        crate::parallel_process::request(guest, CreationRequest::ExecCancel(proof.token.clone()))
            .await?;
    }
    Ok(())
}

pub(crate) async fn arrived<G, T>(guest: &mut G) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let Some(proof) = guest.thread_state().parallel_exec.clone() else {
        // The root's launch exec is configured before any guest syscall. Every
        // subsequent exec and every created child's exec needs its own grant.
        if !guest.thread_state().past_global_first_execve
            && guest.thread_state().parallel_birth.is_none()
        {
            return Ok(());
        }
        return Err(refuse("post-exec-without-grant"));
    };
    let receipt = match guest.post_exec_mapping_receipt() {
        ProcessLifecycleEvidence::Observed(receipt) => receipt,
        ProcessLifecycleEvidence::Unavailable(reason) => {
            return Err(refuse(&format!("unproven: {reason}")));
        }
        _ => return Err(refuse("unknown-evidence")),
    };
    validate(&proof, &receipt).map_err(|error| {
        refuse(&format!(
            "{error}; path={:?}; object={:?}; owner={:?}; operation={:?}",
            proof
                .executable
                .as_ref()
                .map(|image| Path::new(std::ffi::OsStr::from_bytes(&image.path))),
            proof.executable.as_ref().map(|image| image.object),
            proof.token.owner,
            proof.token.operation,
        ))
    })?;
    crate::parallel_process::request(
        guest,
        CreationRequest::ExecAuthenticated {
            token: proof.token.clone(),
            after: receipt.owner,
        },
    )
    .await?;
    guest.thread_state_mut().parallel_exec = None;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parallel_files::TaskRegistrations;
    use crate::types::DetTid;
    use crate::types::FilesId;
    use crate::types::MmId;

    #[test]
    fn parallel_exec_rooted_lookup_retains_without_opening_data() {
        let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").expect("owned TMPDIR required"))
            .unwrap();
        std::fs::write(dir.path().join("ordinary"), b"retained object").unwrap();
        let root = File::open(dir.path()).unwrap();
        let ordinary = open_rooted(&root, b"ordinary").unwrap();
        let flags = unsafe { libc::fcntl(ordinary.as_raw_fd(), libc::F_GETFL) };
        assert_ne!(flags, -1);
        assert_eq!(
            flags & libc::O_PATH,
            libc::O_PATH,
            "exec lookup must retain an O_PATH object before any data open"
        );
        let original = ordinary.metadata().unwrap();
        std::fs::rename(dir.path().join("ordinary"), dir.path().join("moved")).unwrap();
        let replaced = CString::new(dir.path().join("ordinary").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(replaced.as_ptr(), 0o700) }, 0);
        let opened = image_file(ordinary).unwrap();
        assert_eq!(
            (
                opened.metadata().unwrap().dev(),
                opened.metadata().unwrap().ino()
            ),
            (original.dev(), original.ino()),
            "data open must use the retained object after replacement"
        );
        assert_eq!(bytes(&opened).unwrap(), b"retained object");
        // With no FIFO writer, a data open would block. This assertion above
        // makes the original wrong open flags fail by name before that call.
        for role in ["executable", "interpreter"] {
            let fifo = dir.path().join(role);
            let cpath = CString::new(fifo.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o700) }, 0);
            let held = open_rooted(&root, role.as_bytes()).unwrap();
            let result = image(held);
            assert_eq!(
                result.err().map(|error| error.to_string()).as_deref(),
                Some("parallel-process-exec-input-nonregular-or-privileged"),
                "a {role} FIFO with no writer must refuse without a data open"
            );
        }
    }

    // Receipt classifier inputs, not proof that a backend produced a mapping.
    // The standalone provider controls and runtime captures establish that.
    fn fixture(name: &str) -> (Proof, PostExecMappingReceipt, PathBuf) {
        let dir = PathBuf::from(std::env::var_os("TMPDIR").expect("owned TMPDIR required"));
        let path = dir.join(format!("mapped-exec-model-{name}-{}", std::process::id()));
        let data = vec![7; 512];
        std::fs::write(&path, &data).unwrap();
        let file = File::open(&path).unwrap();
        let meta = file.metadata().unwrap();
        let object = NativeMappedObject {
            device: meta.dev(),
            inode: meta.ino(),
        };
        let image = Image {
            file,
            path: path.as_os_str().as_bytes().to_vec(),
            object,
            superblock: 23,
            digest: Sha256::digest(&data).to_vec(),
            note: vec![4, 5],
            entry: 0x1000,
            phoff: 0,
            phnum: 1,
            phentsize: 56,
            dynamic: false,
            segments: vec![Segment {
                offset: 0,
                address: 0x1000,
                size: 512,
                flags: 5,
            }],
            interp: None,
        };
        let tid = DetTid::from_raw(3);
        let mut registrations = TaskRegistrations::default();
        let owner = LeaseOwner {
            thread: tid,
            process: tid,
            mm: MmId::initial(tid),
            files: FilesId::initial(tid),
            lifetime: registrations.register(tid, tid).unwrap(),
        };
        let before = NativeProcessIdentity {
            owner: 9,
            tid: reverie::Pid::from_raw(3),
            exec_epoch: 2,
        };
        let token = Token {
            owner,
            before,
            operation: ExternalOpId::new(tid, 7),
            objects: vec![RawInode::new(object.device, object.inode)],
            failure: None,
        };
        let receipt = PostExecMappingReceipt {
            owner: NativeProcessIdentity {
                exec_epoch: 3,
                ..before
            },
            executable: object,
            instruction_pointer: 0x1000,
            stack_pointer: 0x8000,
            auxiliary_vector: vec![
                (libc::AT_SECURE, 0),
                (libc::AT_ENTRY, 0x1000),
                (libc::AT_PHDR, 0x1000),
                (libc::AT_PHNUM, 1),
                (libc::AT_PHENT, 56),
                (libc::AT_BASE, 0),
            ],
            mappings: vec![reverie::NativeImageMapping {
                start: 0x1000,
                end: 0x2000,
                offset: 0,
                permissions: 5,
                superblock_device: 23,
                inode: object.inode,
                path: image.path.clone(),
                build_id: image.note.clone(),
            }],
        };
        (
            Proof {
                token,
                root: File::open(&dir).unwrap(),
                cwd: File::open(&dir).unwrap(),
                executable: Some(image),
                interpreter: None,
            },
            receipt,
            path,
        )
    }

    #[test]
    fn parallel_exec_receipt_binds_owner_object_geometry_and_bytes() {
        let (proof, receipt, path) = fixture("receipt");
        validate(&proof, &receipt).unwrap();
        for field in 0..10 {
            let mut changed = receipt.clone();
            match field {
                0 => changed.owner.owner += 1,
                1 => changed.owner.exec_epoch += 1,
                2 => changed.executable.inode += 1,
                3 => changed.mappings[0].superblock_device += 1,
                4 => changed.mappings[0].path.push(b'x'),
                5 => changed.mappings[0].build_id.push(9),
                6 => changed.mappings[0].offset += 1,
                7 => changed.instruction_pointer += 1,
                8 => changed.auxiliary_vector.push((libc::AT_ENTRY, 0x1000)),
                9 => changed.mappings[0].permissions = 1,
                _ => unreachable!(),
            }
            assert!(
                validate(&proof, &changed).is_err(),
                "exec receipt must reject changed fact {field}"
            );
        }
        std::fs::write(&path, vec![8; 512]).unwrap();
        assert!(
            validate(&proof, &receipt)
                .unwrap_err()
                .to_string()
                .contains("content-changed"),
            "retained ELF content must be rechecked at post-exec"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn parallel_exec_failure_only_never_authenticates_a_successful_image() {
        let (mut proof, receipt, path) = fixture("failure");
        proof.token.failure = Some(libc::ENOENT);
        assert!(
            validate(&proof, &receipt)
                .unwrap_err()
                .to_string()
                .contains("failure-only-outcome-mismatch"),
            "file appearance cannot authorize replacement-image execution"
        );
        std::fs::remove_file(path).unwrap();
    }
}
