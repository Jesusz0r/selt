//! One owner for crash-durability fsyncs.
//!
//! `sync_directory` fsyncs the directory it is given, while `sync_parent_dir`
//! fsyncs the directory containing the file path it is given (for a file just
//! renamed into place).

use std::fs::File;
use std::io;
use std::path::Path;

/// Fsync `directory` itself so a rename inside it survives a crash.
pub fn sync_directory(directory: &Path) -> io::Result<()> {
    let dir = File::open(directory)?;
    dir.sync_all()
}

/// Fsync the parent directory containing `path`.
pub fn sync_parent_dir(path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "path has no parent directory")
    })?;
    let dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    sync_directory(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn sync_directory_and_parent_succeed_on_real_dir() {
        let dir = std::env::temp_dir().join(format!("selt-fsync-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("item.txt");
        fs::write(&file_path, b"ok").unwrap();

        sync_directory(&dir).unwrap();
        sync_parent_dir(&file_path).unwrap();

        let _ = fs::remove_dir_all(&dir);
    }
}
