//! Canonical `mmap(MAP_SHARED)` double-buffered frame transport for Web Preview.
//!
//! Avoids per-frame `open`/`write`/`read`/`close` syscalls and multi-megabyte
//! disk churn when streaming HiDPI RGBA frames between `selt-browser-engine`
//! and `selt-runtime`.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Copies only the listed `[x, y, w, h]` texel rectangles from `src` into `dst`
/// (both tightly packed `width * height * 4` RGBA8 buffers).
pub fn copy_rgba_rects(dst: &mut [u8], src: &[u8], width: u32, height: u32, rects: &[[u32; 4]]) {
    let row_bytes = (width as usize).saturating_mul(4);
    let total = row_bytes.saturating_mul(height as usize);
    if row_bytes == 0 || dst.len() < total || src.len() < total {
        return;
    }
    for &[rx, ry, rw, rh] in rects {
        if rw == 0 || rh == 0 || rx >= width || ry >= height {
            continue;
        }
        let x0 = rx as usize;
        let y0 = ry as usize;
        let x1 = rx.saturating_add(rw).min(width) as usize;
        let y1 = ry.saturating_add(rh).min(height) as usize;
        let span_bytes = (x1 - x0) * 4;
        if span_bytes == 0 {
            continue;
        }
        for y in y0..y1 {
            let off = y * row_bytes + x0 * 4;
            dst[off..off + span_bytes].copy_from_slice(&src[off..off + span_bytes]);
        }
    }
}

#[cfg(unix)]
mod unix_mmap {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt as _;

    use super::*;

    fn zero_fill_extend(file: &mut File, current_len: u64, target: u64) -> io::Result<()> {
        use std::io::{Seek as _, SeekFrom, Write as _};

        file.seek(SeekFrom::Start(current_len))?;
        let zeros = [0u8; 64 * 1024];
        let mut remaining = target.saturating_sub(current_len);
        while remaining > 0 {
            let chunk = (remaining as usize).min(zeros.len());
            file.write_all(&zeros[..chunk])?;
            remaining -= chunk as u64;
        }
        Ok(())
    }

    /// Preallocates physical backing blocks up to `target` before `mmap` so a
    /// subsequent `copy_from_slice` cannot trigger `SIGBUS` when disk is full.
    fn preallocate_file(file: &mut File, current_len: u64, target: u64) -> io::Result<()> {
        if target <= current_len {
            return Ok(());
        }
        let delta = target - current_len;

        #[cfg(target_os = "macos")]
        {
            let fd = file.as_raw_fd();
            let delta_off = libc::off_t::try_from(delta).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "frame allocation size overflow",
                )
            })?;
            let mut store = libc::fstore_t {
                fst_flags: libc::F_ALLOCATECONTIG | libc::F_ALLOCATEALL,
                fst_posmode: libc::F_PEOFPOSMODE,
                fst_offset: 0,
                fst_length: delta_off,
                fst_bytesalloc: 0,
            };
            // SAFETY: `fd` is a valid open file descriptor and `&mut store` is a valid `fstore_t`.
            let mut rc = unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, &mut store) };
            if rc == -1 {
                store.fst_flags = libc::F_ALLOCATEALL;
                // SAFETY: `fd` is a valid open file descriptor and `&mut store` is a valid `fstore_t`.
                rc = unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, &mut store) };
            }
            if rc == 0 {
                return file.set_len(target);
            }
            let err = io::Error::last_os_error();
            if matches!(
                err.raw_os_error(),
                Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EINVAL)
            ) {
                return zero_fill_extend(file, current_len, target);
            }
            Err(err)
        }

        #[cfg(target_os = "linux")]
        {
            let fd = file.as_raw_fd();
            let off = libc::off_t::try_from(current_len).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "frame offset overflow")
            })?;
            let len = libc::off_t::try_from(delta).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "frame allocation size overflow",
                )
            })?;
            // SAFETY: `fd` is a valid open file descriptor.
            let rc = unsafe { libc::posix_fallocate(fd, off, len) };
            if rc == 0 {
                return Ok(());
            }
            if matches!(rc, libc::EOPNOTSUPP | libc::EINVAL | libc::ENOSYS) {
                return zero_fill_extend(file, current_len, target);
            }
            Err(io::Error::from_raw_os_error(rc))
        }

        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = delta;
            zero_fill_extend(file, current_len, target)
        }
    }

    /// Writable memory-mapped frame slot backed by a grow-only file.
    pub struct MappedFrameWriter {
        path: PathBuf,
        file: File,
        ptr: *mut u8,
        capacity: usize,
    }

    // SAFETY: `MappedFrameWriter` owns its mapping exclusively and only exposes
    // mutable access through `&mut self`.
    unsafe impl Send for MappedFrameWriter {}

    impl MappedFrameWriter {
        pub fn open(path: PathBuf, initial_len: usize) -> io::Result<Self> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)?;
            let mut this = Self {
                path,
                file,
                ptr: std::ptr::null_mut(),
                capacity: 0,
            };
            if initial_len > 0 {
                let _ = this.ensure_capacity(initial_len)?;
            }
            Ok(this)
        }

        pub fn path(&self) -> &Path {
            &self.path
        }

        fn unmap(&mut self) {
            if !self.ptr.is_null() && self.capacity > 0 {
                // SAFETY: `self.ptr` was returned by `libc::mmap` with length `self.capacity`.
                unsafe {
                    libc::munmap(self.ptr.cast(), self.capacity);
                }
            }
            self.ptr = std::ptr::null_mut();
            self.capacity = 0;
        }

        /// Ensures the mapped region is at least `needed` bytes. Grow-only so
        /// concurrent readers never encounter `SIGBUS` from truncation.
        fn ensure_capacity(&mut self, needed: usize) -> io::Result<&mut [u8]> {
            if needed == 0 {
                return Ok(&mut []);
            }
            if needed > self.capacity {
                self.unmap();
                let current_len = self.file.metadata()?.len() as usize;
                // Round up to 1 MiB granularity to avoid remapping on small resizes.
                let align = 1024 * 1024;
                let target = needed
                    .div_ceil(align)
                    .saturating_mul(align)
                    .max(current_len);
                if target > current_len {
                    preallocate_file(&mut self.file, current_len as u64, target as u64)?;
                }
                // SAFETY: `self.file` is open read/write and has length >= `target`.
                let mapped = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        target,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_SHARED,
                        self.file.as_raw_fd(),
                        0,
                    )
                };
                if mapped == libc::MAP_FAILED {
                    return Err(io::Error::last_os_error());
                }
                self.ptr = mapped.cast();
                self.capacity = target;
            }
            // SAFETY: `self.ptr` is valid and uniquely owned for `self.capacity >= needed` bytes.
            Ok(unsafe { std::slice::from_raw_parts_mut(self.ptr, needed) })
        }

        pub fn write_full(&mut self, src: &[u8]) -> io::Result<()> {
            let dst = self.ensure_capacity(src.len())?;
            dst.copy_from_slice(src);
            Ok(())
        }

        pub fn write_rects(
            &mut self,
            width: u32,
            height: u32,
            src: &[u8],
            rects: &[[u32; 4]],
        ) -> io::Result<()> {
            let total = (width as usize)
                .saturating_mul(height as usize)
                .saturating_mul(4);
            if src.len() < total || total == 0 {
                return Ok(());
            }
            let dst = self.ensure_capacity(total)?;
            copy_rgba_rects(dst, src, width, height, rects);
            Ok(())
        }
    }

    impl Drop for MappedFrameWriter {
        fn drop(&mut self) {
            self.unmap();
        }
    }

    /// Read-only memory-mapped frame slot cached by `selt-runtime`.
    pub struct MappedFrameReader {
        file: File,
        ptr: *const u8,
        capacity: usize,
    }

    // SAFETY: `MappedFrameReader` only reads through immutable slices and owns its mapping.
    unsafe impl Send for MappedFrameReader {}

    impl MappedFrameReader {
        pub fn open(path: &Path, needed: usize) -> io::Result<Self> {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)?;
            let mut this = Self {
                file,
                ptr: std::ptr::null(),
                capacity: 0,
            };
            let _ = this.slice(needed)?;
            Ok(this)
        }

        fn unmap(&mut self) {
            if !self.ptr.is_null() && self.capacity > 0 {
                // SAFETY: `self.ptr` was returned by `libc::mmap` with length `self.capacity`.
                unsafe {
                    libc::munmap(self.ptr.cast_mut().cast(), self.capacity);
                }
            }
            self.ptr = std::ptr::null();
            self.capacity = 0;
        }

        pub fn slice(&mut self, needed: usize) -> io::Result<&[u8]> {
            if needed == 0 {
                return Ok(&[]);
            }
            if needed > self.capacity {
                self.unmap();
                let file_len = self.file.metadata()?.len() as usize;
                if file_len < needed {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("mapped frame too small: {file_len} < {needed}"),
                    ));
                }
                // SAFETY: `self.file` is open read-only with length `file_len >= needed`.
                let mapped = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        file_len,
                        libc::PROT_READ,
                        libc::MAP_SHARED,
                        self.file.as_raw_fd(),
                        0,
                    )
                };
                if mapped == libc::MAP_FAILED {
                    return Err(io::Error::last_os_error());
                }
                self.ptr = mapped.cast();
                self.capacity = file_len;
            }
            // SAFETY: `self.ptr` is valid for `self.capacity >= needed` bytes.
            Ok(unsafe { std::slice::from_raw_parts(self.ptr, needed) })
        }
    }

    impl Drop for MappedFrameReader {
        fn drop(&mut self) {
            self.unmap();
        }
    }
}

#[cfg(unix)]
pub use unix_mmap::{MappedFrameReader, MappedFrameWriter};

#[cfg(not(unix))]
mod fallback_io {
    use super::*;

    pub struct MappedFrameWriter {
        path: PathBuf,
        buf: Vec<u8>,
    }

    impl MappedFrameWriter {
        pub fn open(path: PathBuf, initial_len: usize) -> io::Result<Self> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            Ok(Self {
                path,
                buf: vec![0; initial_len],
            })
        }

        pub fn path(&self) -> &Path {
            &self.path
        }

        pub fn write_full(&mut self, src: &[u8]) -> io::Result<()> {
            self.buf.resize(src.len(), 0);
            self.buf.copy_from_slice(src);
            std::fs::write(&self.path, &self.buf)
        }

        pub fn write_rects(
            &mut self,
            width: u32,
            height: u32,
            src: &[u8],
            rects: &[[u32; 4]],
        ) -> io::Result<()> {
            let total = (width as usize)
                .saturating_mul(height as usize)
                .saturating_mul(4);
            self.buf.resize(total, 0);
            copy_rgba_rects(&mut self.buf, src, width, height, rects);
            std::fs::write(&self.path, &self.buf)
        }
    }

    pub struct MappedFrameReader {
        path: PathBuf,
        buf: Vec<u8>,
    }

    impl MappedFrameReader {
        pub fn open(path: &Path, _needed: usize) -> io::Result<Self> {
            Ok(Self {
                path: path.to_path_buf(),
                buf: Vec::new(),
            })
        }

        pub fn slice(&mut self, needed: usize) -> io::Result<&[u8]> {
            self.buf = std::fs::read(&self.path)?;
            if self.buf.len() < needed {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "frame file shorter than expected",
                ));
            }
            Ok(&self.buf[..needed])
        }
    }
}

#[cfg(not(unix))]
pub use fallback_io::{MappedFrameReader, MappedFrameWriter};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapped_writer_and_reader_roundtrip_full_and_partial_rects() {
        let dir = std::env::temp_dir().join(format!("selt-shm-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("slot-0.rgba");
        let w = 8u32;
        let h = 6u32;
        let mut frame = vec![10u8; (w * h * 4) as usize];

        let mut writer = MappedFrameWriter::open(path.clone(), frame.len()).unwrap();
        writer.write_full(&frame).unwrap();

        let mut reader = MappedFrameReader::open(&path, frame.len()).unwrap();
        assert_eq!(reader.slice(frame.len()).unwrap(), frame.as_slice());

        // Patch a 2x2 sub-rect at (3, 2).
        for y in 2..4usize {
            for x in 3..5usize {
                let off = (y * w as usize + x) * 4;
                frame[off..off + 4].copy_from_slice(&[200, 150, 50, 255]);
            }
        }
        writer.write_rects(w, h, &frame, &[[3, 2, 2, 2]]).unwrap();

        let mapped = reader.slice(frame.len()).unwrap();
        assert_eq!(mapped, frame.as_slice());

        // Grow beyond 1 MiB to verify dynamic remapping on both sides.
        let big = vec![77u8; 1024 * 1024 + 4096];
        writer.write_full(&big).unwrap();
        assert_eq!(reader.slice(big.len()).unwrap(), big.as_slice());

        drop(reader);
        drop(writer);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn mapped_writer_rejects_symlinks_and_preallocates_blocks() {
        use std::os::unix::fs::MetadataExt as _;

        let dir = std::env::temp_dir().join(format!("selt-shm-nofollow-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("victim.txt");
        std::fs::write(&target, b"untouched").unwrap();
        let link = dir.join("slot-link.rgba");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(
            MappedFrameWriter::open(link, 4096).is_err(),
            "MappedFrameWriter::open must reject symlinks via O_NOFOLLOW"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");

        let real_slot = dir.join("slot-real.rgba");
        let writer = MappedFrameWriter::open(real_slot.clone(), 4096).unwrap();
        let meta = std::fs::metadata(&real_slot).unwrap();
        assert!(meta.len() >= 1024 * 1024);
        assert!(
            meta.blocks() > 0,
            "backing blocks should be preallocated before mmap"
        );
        drop(writer);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
