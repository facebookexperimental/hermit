/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Failure-only exec lookup contract. An error never permits a new image.

/// Only actual Linux absence / non-directory errors mint this restricted
/// result. Permission failures and every unknown lookup remain refused.
pub(super) fn captured_failure(errno: Option<i32>) -> Option<i32> {
    errno.filter(|errno| matches!(*errno, 2 | 20))
}

/// None is successful exec. It cannot consume a failure-only grant.
pub(super) fn returned_failure(expected: i32, actual: Option<i32>) -> Result<(), &'static str> {
    if matches!(expected, 2 | 20) && actual == Some(expected) {
        Ok(())
    } else {
        Err("parallel-process-exec-failure-only-outcome-mismatch")
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::fs::{self};
    use std::path::PathBuf;

    use super::*;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new(name: &str) -> Self {
            let root = PathBuf::from(std::env::var_os("TMPDIR").expect("owned TMPDIR required"));
            let path = root.join(format!("exec-lookup-{name}-{}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn lookup(&self, path: &str) -> Result<File, std::io::Error> {
            File::open(self.0.join(path))
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn path_search_carries_two_real_missing_results_then_an_object() {
        let f = Fixture::new("path");
        fs::write(f.0.join("hit"), b"retained input").unwrap();
        let misses: Vec<_> = ["missing-a", "missing-b"]
            .iter()
            .map(|path| captured_failure(f.lookup(path).unwrap_err().raw_os_error()))
            .collect();
        let hit = f.lookup("hit").unwrap();
        assert_eq!(
            misses,
            vec![Some(2), Some(2)],
            "PATH misses must retain both actual ENOENT results"
        );
        assert!(hit.metadata().unwrap().is_file());
        // ELF authentication is separate and cannot be inferred from this row.
    }

    #[test]
    fn a_file_as_a_directory_component_retains_enotdir() {
        let f = Fixture::new("enotdir");
        fs::write(f.0.join("file"), b"").unwrap();
        let error = f.lookup("file/child").unwrap_err();
        assert_eq!(
            captured_failure(error.raw_os_error()),
            Some(20),
            "non-directory component must retain actual ENOTDIR"
        );
    }

    #[test]
    fn file_appearing_after_lookup_never_gets_image_permission() {
        let f = Fixture::new("appears");
        let error = f.lookup("later").unwrap_err();
        assert_eq!(error.raw_os_error(), Some(2));
        fs::write(f.0.join("later"), b"now exists").unwrap();
        assert!(f.lookup("later").is_ok());
        assert_eq!(
            returned_failure(2, None),
            Err("parallel-process-exec-failure-only-outcome-mismatch"),
            "an unexpected successful exec cannot consume an absent-path grant"
        );
        assert!(
            returned_failure(2, Some(20)).is_err(),
            "errno mismatch must refuse"
        );
        assert!(
            returned_failure(13, Some(13)).is_err(),
            "unknown lookup cannot mint a grant"
        );
        assert!(returned_failure(2, Some(2)).is_ok());
        assert!(returned_failure(20, Some(20)).is_ok());
    }
}
