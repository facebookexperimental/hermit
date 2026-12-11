/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Import the original pathname before classification or component collapse.
//!
//! Linux getname_flags uses strncpy_from_user with PATH_MAX including NUL.
//! A fault after that bound cannot replace ENAMETOOLONG with EFAULT. This
//! prototype repair applies to the logical parallel profiles; OFF retains
//! its previous import. It does not bound argv, environment or other C strings.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::path::PathBuf;

use reverie::Errno;
use reverie::Error;
use reverie::Guest;
use reverie::syscalls::FromToRaw;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::NativeUserReadError;
use reverie::syscalls::PathPtr;
use reverie::syscalls::ReadAddr;

use crate::Detcore;
use crate::record_or_replay::RecordOrReplay;

pub(crate) fn read<G, T>(guest: &G, path: PathPtr<'_>) -> Result<PathBuf, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    read_memory(
        &guest.memory(),
        path,
        guest.config().logical_parallel_frontiers(),
    )
}

pub(crate) fn read_memory<M: MemoryAccess>(
    memory: &M,
    path: PathPtr<'_>,
    bounded: bool,
) -> Result<PathBuf, Error> {
    if !bounded {
        return path.read(memory).map_err(Into::into);
    }
    let bytes = read_native_path(
        memory,
        Some(path).into_raw() as u64,
        libc::PATH_MAX as usize,
    )?;
    let path = PathBuf::from(OsString::from_vec(bytes));
    require_original_path_length(&path)?;
    Ok(path)
}

pub(crate) fn read_bytes<G, T>(guest: &G, address: usize) -> Result<Vec<u8>, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let path = PathPtr::from_ptr(address as *const libc::c_char).ok_or(Errno::EFAULT)?;
    Ok(read(guest, path)?.into_os_string().into_vec())
}

pub(crate) fn require_original_path_length(path: &Path) -> Result<(), Errno> {
    // getname_flags copies PATH_MAX bytes including NUL, before component
    // lookup. Check the imported query, never a longer dirfd/cwd expansion.
    if path.as_os_str().len() >= libc::PATH_MAX as usize {
        Err(Errno::ENAMETOOLONG)
    } else {
        Ok(())
    }
}

/// Import only after the provider proves native data-read permission. This
/// retains the original spelling and PATH_MAX policy in Detcore; the memory
/// provider knows nothing about paths. An uncertain observation fails the run
/// by name, never becomes a guest errno. The caller retains its stopped task
/// and stable MM (private compute process or held shared-MM vfork parent).
fn read_native_path<M: MemoryAccess>(
    memory: &M,
    address: u64,
    limit: usize,
) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    while bytes.len() < limit {
        let start = address
            .checked_add(bytes.len() as u64)
            .ok_or(Errno::EFAULT)?;
        let count = (4096 - start as usize % 4096).min(limit - bytes.len());
        let mut chunk = vec![0; count];
        match memory.read_native_user_page(start as usize, &mut chunk) {
            Ok(()) => {}
            Err(NativeUserReadError::Fault) => return Err(Errno::EFAULT.into()),
            Err(error) => {
                return Err(
                    anyhow::anyhow!("logical-pathname-user-access-unproven: {error}").into(),
                );
            }
        }
        if let Some(end) = chunk.iter().position(|byte| *byte == 0) {
            bytes.extend_from_slice(&chunk[..end]);
            return Ok(bytes);
        }
        bytes.extend(chunk);
    }
    Ok(bytes)
}

/// Legacy bounded observer read, used for xattr names and the KVM other-process
/// procfs getname check. Its page/bound behavior avoids looking beyond the cap,
/// but observer permissions are NOT Linux native-copy permissions (notably x86
/// write-only mappings and remote protection keys). The logical parallel path
/// uses `read_native_path`; this legacy KVM caller is outside that profile.
pub(crate) fn read_guest_string<M: MemoryAccess>(
    memory: &M,
    address: u64,
    limit: usize,
) -> Result<Vec<u8>, Errno> {
    const PAGE: u64 = 4096;
    let mut name = Vec::new();
    while name.len() < limit {
        let start = address
            .checked_add(name.len() as u64)
            .ok_or(Errno::EFAULT)?;
        let page_left = (PAGE - start % PAGE) as usize;
        let mut chunk = vec![0u8; page_left.min(limit - name.len())];
        let chunk_address =
            reverie::syscalls::Addr::<u8>::from_raw(start as usize).ok_or(Errno::EFAULT)?;
        memory
            .read_exact_with_user_access(chunk_address, &mut chunk)
            .map_err(|_| Errno::EFAULT)?;
        match chunk.iter().position(|byte| *byte == 0) {
            Some(end) => {
                name.extend_from_slice(&chunk[..end]);
                return Ok(name);
            }
            None => name.extend_from_slice(&chunk),
        }
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::IoSlice;
    use std::io::IoSliceMut;

    use reverie::syscalls::Addr;

    use super::*;

    const BASE: usize = 4096;

    struct Pages {
        bytes: Vec<u8>,
        user_readable: bool,
        native_unproved: bool,
        user_reads: RefCell<Vec<(usize, usize)>>,
    }

    impl Pages {
        fn new(bytes: Vec<u8>) -> Self {
            Self {
                bytes,
                user_readable: true,
                native_unproved: false,
                user_reads: RefCell::new(Vec::new()),
            }
        }

        fn at(&self, offset: usize, bounded: bool) -> Result<PathBuf, Errno> {
            match read_memory(
                self,
                PathPtr::from_ptr((BASE + offset) as *const libc::c_char).unwrap(),
                bounded,
            ) {
                Ok(path) => Ok(path),
                Err(Error::Errno(errno)) => Err(errno),
                Err(error) => panic!("fake-page access unexpectedly unproved: {error}"),
            }
        }

        fn copy(&self, address: usize, output: &mut [u8]) -> Result<usize, Errno> {
            let offset = address.checked_sub(BASE).ok_or(Errno::EFAULT)?;
            let end = offset.checked_add(output.len()).ok_or(Errno::EFAULT)?;
            let input = self.bytes.get(offset..end).ok_or(Errno::EFAULT)?;
            output.copy_from_slice(input);
            Ok(output.len())
        }
    }

    impl MemoryAccess for Pages {
        fn read_native_user_page(
            &self,
            address: usize,
            output: &mut [u8],
        ) -> Result<(), NativeUserReadError> {
            self.user_reads.borrow_mut().push((address, output.len()));
            if self.native_unproved {
                return Err(NativeUserReadError::Unproven("test-observer-error"));
            }
            if !self.user_readable {
                return Err(NativeUserReadError::Fault);
            }
            self.copy(address, output)
                .map(|_| ())
                .map_err(|_| NativeUserReadError::Fault)
        }

        fn read_vectored(
            &self,
            input: &[IoSlice<'_>],
            output: &mut [IoSliceMut<'_>],
        ) -> Result<usize, Errno> {
            assert_eq!(input.len(), 1);
            assert_eq!(output.len(), 1);
            self.copy(input[0].as_ptr() as usize, &mut output[0])
        }

        fn write_vectored(
            &mut self,
            _input: &[IoSlice<'_>],
            _output: &mut [IoSliceMut<'_>],
        ) -> Result<usize, Errno> {
            panic!("pathname import must never write guest memory")
        }

        fn read_exact_with_user_access<'a, A>(
            &self,
            address: A,
            output: &mut [u8],
        ) -> Result<(), Errno>
        where
            A: Into<Addr<'a, u8>>,
        {
            let address = address.into().as_raw();
            self.user_reads.borrow_mut().push((address, output.len()));
            if !self.user_readable {
                return Err(Errno::EFAULT);
            }
            self.copy(address, output).map(|_| ())
        }
    }

    #[test]
    fn no_nul_within_path_max_wins_over_readable_or_unmapped_tail() {
        for size in [4096, 8192] {
            let mut bytes = vec![b'/'; size];
            if size > 4096 {
                bytes[4608] = 0;
            }
            let memory = Pages::new(bytes);
            assert_eq!(memory.at(0, true), Err(Errno::ENAMETOOLONG));
            assert_eq!(
                *memory.user_reads.borrow(),
                [(BASE, 4096)],
                "pathname import must stop at PATH_MAX before touching the tail"
            );
        }
    }

    #[test]
    fn nul_in_last_readable_byte_succeeds_but_needed_tail_faults() {
        let mut bytes = vec![b'/'; 4096];
        bytes[4095] = 0;
        let memory = Pages::new(bytes);
        assert_eq!(memory.at(0, true).unwrap().as_os_str().len(), 4095);
        assert_eq!(memory.at(1, true).unwrap().as_os_str().len(), 4094);
        let memory = Pages::new(vec![b'/'; 4096]);
        assert_eq!(memory.at(1, true), Err(Errno::EFAULT));
        assert_eq!(
            *memory.user_reads.borrow(),
            [(BASE + 1, 4095), (BASE + 4096, 1)]
        );
    }

    #[test]
    fn pathname_import_uses_guest_permissions_and_preserves_original_bytes() {
        let mut bytes = vec![0; 4096];
        let name = b"./a//../\xff";
        bytes[..name.len()].copy_from_slice(name);
        let mut memory = Pages::new(bytes);
        assert_eq!(
            memory.at(0, true).unwrap().into_os_string().into_vec(),
            name
        );
        memory.user_readable = false;
        assert_eq!(memory.at(0, true), Err(Errno::EFAULT));
    }

    #[test]
    fn off_import_and_non_path_cstrings_keep_the_legacy_reader() {
        let mut bytes = vec![b'/'; 8192];
        bytes[4608] = 0;
        let memory = Pages::new(bytes);
        assert_eq!(memory.at(0, false).unwrap().as_os_str().len(), 4608);
        assert!(
            memory.user_reads.borrow().is_empty(),
            "OFF must keep the old reader"
        );
        assert_eq!(
            memory
                .read_cstring(Addr::from_raw(BASE).unwrap())
                .unwrap()
                .as_bytes()
                .len(),
            4608
        );
        let memory = Pages::new(vec![b'/'; 4096]);
        assert_eq!(memory.at(0, false), Err(Errno::EFAULT));
        assert_eq!(memory.at(0, true), Err(Errno::ENAMETOOLONG));
    }
    #[test]
    fn observer_failure_is_a_named_refusal_not_a_guest_errno() {
        let mut memory = Pages::new(vec![0; 4096]);
        memory.native_unproved = true;
        let error = read_memory(
            &memory,
            PathPtr::from_ptr(BASE as *const libc::c_char).unwrap(),
            true,
        )
        .unwrap_err();
        assert!(
            !matches!(error, Error::Errno(_)),
            "observer failure must not fabricate a guest errno"
        );
        assert!(
            error
                .to_string()
                .contains("logical-pathname-user-access-unproven")
        );
    }
}
