//! What one worker has on this host's disk, whether or not its files still
//! have a name: a sort's do not.

use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The bytes of disk under the files in `dirs`, and under those without a name
/// that process `pid` has open.
pub fn used_by(pid: u32, dirs: &[PathBuf]) -> io::Result<u64> {
    let mut seen = HashSet::new();
    let mut used = 0;
    let mut count = |file: Metadata| {
        if file.is_file() && seen.insert((file.dev(), file.ino())) {
            // `st_blocks` is in 512s whatever the file system.
            used += file.blocks() * 512;
        }
    };
    for dir in dirs {
        walk(dir, &mut count)?;
    }
    let open = match fs::read_dir(format!("/proc/{pid}/fd")) {
        Ok(open) => open,
        // It has ended, or this host has no `/proc`.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(used),
        Err(e) => return Err(e),
    };
    for descriptor in open {
        if let Some(file) = present(fs::metadata(descriptor?.path()))? {
            if file.nlink() == 0 {
                count(file);
            }
        }
    }
    Ok(used)
}

fn walk(dir: &Path, count: &mut impl FnMut(Metadata)) -> io::Result<()> {
    let Some(entries) = present(fs::read_dir(dir))? else {
        return Ok(());
    };
    for entry in entries {
        let Some(entry) = present(entry)? else {
            continue;
        };
        match present(entry.metadata())? {
            Some(file) if file.is_dir() => walk(&entry.path(), count)?,
            Some(file) => count(file),
            None => {}
        }
    }
    Ok(())
}

/// What is removed while it is looked at takes nothing.
fn present<T>(found: io::Result<T>) -> io::Result<Option<T>> {
    match found {
        Ok(found) => Ok(Some(found)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn files_with_and_without_a_name_are_counted_once() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = [dir.path().to_owned(), dir.path().join("none")];
        let mb = vec![1; 1 << 20];
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/a"), &mb).unwrap();
        fs::hard_link(dir.path().join("sub/a"), dir.path().join("b")).unwrap();
        let mut unnamed = tempfile::tempfile_in(dir.path()).unwrap();
        unnamed.write_all(&mb).unwrap();
        unnamed.sync_all().unwrap();
        fs::File::open(dir.path().join("b"))
            .unwrap()
            .sync_all()
            .unwrap();
        let used = used_by(std::process::id(), &dirs).unwrap();
        // Another test's unnamed files, if any, are small.
        assert!((2 << 20..3 << 20).contains(&used), "{used}");
        drop(unnamed);
        let used = used_by(std::process::id(), &dirs).unwrap();
        assert!((1 << 20..2 << 20).contains(&used), "{used}");
    }
}
