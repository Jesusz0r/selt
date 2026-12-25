//! Canonical `mmap(MAP_SHARED)` double-buffered RGBA frame transport shared across
//! Selt's out-of-process Computer Use engines (`selt-browser-engine` and future
//! `selt-desktop-engine`).
//!
//! Avoids per-frame `open`/`write`/`read`/`close` syscalls and multi-megabyte
//! disk churn when streaming HiDPI RGBA frames to `selt-runtime`.

use std::io;
use std::path::{Path, PathBuf};

/// URI prefix identifying an in-RAM POSIX shared-memory frame slot (`shm:///selt-...`).
pub const SHM_URI_PREFIX: &str = "shm://";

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
    use std::ffi::CString;
    use std::fs::{File, OpenOptions};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::OpenOptionsExt as _;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    use std::sync::OnceLock;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    const ALIGN_BYTES: usize = 1024 * 1024;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    const INITIAL_SHM_MIN_BYTES: usize = 4 * 1024 * 1024;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    static SHM_SEQ: AtomicU64 = AtomicU64::new(1);

    /// Validates that `name` is a Selt-owned POSIX shared-memory name matching
    /// `/selt-[A-Za-z0-9_-]+` and fits within macOS `PSHMNAMLEN - 1` (30 bytes).
    pub(super) fn validate_selt_shm_name(name: &str) -> Option<CString> {
        if !name.starts_with("/selt-") || name.len() <= "/selt-".len() || name.len() > 30 {
            return None;
        }
        if !name[1..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return None;
        }
        CString::new(name).ok()
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn process_shm_nonce() -> u32 {
        static NONCE: OnceLock<u32> = OnceLock::new();
        *NONCE.get_or_init(|| uuid::Uuid::new_v4().as_u128() as u32)
    }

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

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn create_posix_shm(target: usize) -> io::Result<(String, CString, File)> {
        let len = target
            .max(ALIGN_BYTES)
            .div_ceil(ALIGN_BYTES)
            .saturating_mul(ALIGN_BYTES);
        let len_off = libc::off_t::try_from(len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "shm size overflow"))?;
        for _ in 0..8 {
            let seq = SHM_SEQ.fetch_add(1, Ordering::Relaxed);
            // Keep strictly <= 30 chars (macOS PSHMNAMLEN = 31 incl. NUL).
            let name = format!("/selt-{:08x}-{:x}", process_shm_nonce(), seq);
            let c_name = validate_selt_shm_name(&name)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid shm name"))?;
            #[cfg(target_os = "macos")]
            // SAFETY: On macOS arm64, `shm_open` is variadic (`int shm_open(const char*, int, ...)`).
            // Default-promoted `mode_t` MUST be passed as `libc::c_uint`, never `u16`.
            let fd = unsafe {
                libc::shm_open(
                    c_name.as_ptr(),
                    libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                    0o600 as libc::c_uint,
                )
            };
            #[cfg(target_os = "linux")]
            // SAFETY: `c_name` is a valid NUL-terminated POSIX shm name.
            let fd = unsafe {
                libc::shm_open(
                    c_name.as_ptr(),
                    libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                    0o600 as libc::mode_t,
                )
            };
            if fd < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EEXIST) {
                    continue;
                }
                return Err(err);
            }
            #[cfg(unix)]
            // SAFETY: `fd` is a newly opened POSIX shm descriptor.
            unsafe {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            // SAFETY: `fd` is a newly created, uniquely owned open file descriptor.
            let file = unsafe { File::from_raw_fd(fd) };
            // SAFETY: `fd` is valid and `ftruncate` is called exactly once on this new POSIX shm object
            // (macOS XNU rejects subsequent `ftruncate` calls with `EINVAL`).
            let rc = unsafe { libc::ftruncate(file.as_raw_fd(), len_off) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                drop(file);
                // SAFETY: `c_name` is a valid NUL-terminated POSIX shm name.
                unsafe {
                    libc::shm_unlink(c_name.as_ptr());
                }
                return Err(err);
            }
            return Ok((name, c_name, file));
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique POSIX shm name",
        ))
    }

    /// Writable memory-mapped frame slot backed either by pure RAM (POSIX shm on
    /// macOS and Linux) or a regular file.
    pub struct MappedFrameWriter {
        path: PathBuf,
        file: File,
        ptr: *mut u8,
        capacity: usize,
        shm_name: Option<CString>,
        unlink_on_drop: bool,
    }

    // SAFETY: `MappedFrameWriter` owns its mapping exclusively and only exposes
    // mutable access through `&mut self`.
    unsafe impl Send for MappedFrameWriter {}

    impl MappedFrameWriter {
        pub fn open(path: PathBuf, initial_len: usize) -> io::Result<Self> {
            Self::open_file_inner(path, initial_len, false)
        }

        fn open_file_inner(
            path: PathBuf,
            initial_len: usize,
            unlink_on_drop: bool,
        ) -> io::Result<Self> {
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
                shm_name: None,
                unlink_on_drop,
            };
            if initial_len > 0 {
                let _ = this.ensure_capacity(initial_len)?;
            }
            Ok(this)
        }

        /// Opens a RAM-backed frame slot so streaming RGBA pixels never hit the SSD.
        /// Automatically unlinks the slot on `Drop`.
        ///
        /// Falls back to `fallback_dir.join(filename)` (also unlinked on `Drop`) when
        /// RAM shared memory is unavailable (e.g. inside restrictive sandboxes).
        pub fn open_ram(
            fallback_dir: &Path,
            filename: &str,
            initial_len: usize,
        ) -> io::Result<Self> {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            {
                let target = initial_len
                    .max(INITIAL_SHM_MIN_BYTES)
                    .div_ceil(ALIGN_BYTES)
                    .saturating_mul(ALIGN_BYTES);
                match create_posix_shm(target) {
                    Ok((name, c_name, file)) => {
                        // SAFETY: `file` is open read/write and `ftruncate`d to `target`.
                        let mapped = unsafe {
                            libc::mmap(
                                std::ptr::null_mut(),
                                target,
                                libc::PROT_READ | libc::PROT_WRITE,
                                libc::MAP_SHARED,
                                file.as_raw_fd(),
                                0,
                            )
                        };
                        if mapped == libc::MAP_FAILED {
                            let err = io::Error::last_os_error();
                            drop(file);
                            // SAFETY: `c_name` is a valid NUL-terminated POSIX shm name.
                            unsafe {
                                libc::shm_unlink(c_name.as_ptr());
                            }
                            return Err(err);
                        }
                        return Ok(Self {
                            path: PathBuf::from(format!("{SHM_URI_PREFIX}{name}")),
                            file,
                            ptr: mapped.cast(),
                            capacity: target,
                            shm_name: Some(c_name),
                            unlink_on_drop: true,
                        });
                    }
                    Err(err)
                        if matches!(
                            err.raw_os_error(),
                            Some(libc::EPERM | libc::EACCES | libc::ENOSYS | libc::EINVAL)
                        ) || err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err),
                }
            }

            Self::open_file_inner(fallback_dir.join(filename), initial_len, true)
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
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                if self.shm_name.is_some() {
                    let target = needed
                        .div_ceil(ALIGN_BYTES)
                        .saturating_mul(ALIGN_BYTES)
                        .max(self.capacity);
                    let (new_name, new_c_name, new_file) = create_posix_shm(target)?;
                    // SAFETY: `new_file` is open read/write and `ftruncate`d to `target`.
                    let mapped = unsafe {
                        libc::mmap(
                            std::ptr::null_mut(),
                            target,
                            libc::PROT_READ | libc::PROT_WRITE,
                            libc::MAP_SHARED,
                            new_file.as_raw_fd(),
                            0,
                        )
                    };
                    if mapped == libc::MAP_FAILED {
                        let err = io::Error::last_os_error();
                        drop(new_file);
                        // SAFETY: `new_c_name` is a valid NUL-terminated POSIX shm name.
                        unsafe {
                            libc::shm_unlink(new_c_name.as_ptr());
                        }
                        return Err(err);
                    }
                    self.unmap();
                    let old_file = std::mem::replace(&mut self.file, new_file);
                    drop(old_file);
                    if let Some(old_c_name) = self.shm_name.replace(new_c_name) {
                        // SAFETY: `old_c_name` is a valid NUL-terminated POSIX shm name.
                        unsafe {
                            libc::shm_unlink(old_c_name.as_ptr());
                        }
                    }
                    self.path = PathBuf::from(format!("{SHM_URI_PREFIX}{new_name}"));
                    self.ptr = mapped.cast();
                    self.capacity = target;
                    // SAFETY: `self.ptr` is valid and uniquely owned for `self.capacity >= needed` bytes.
                    return Ok(unsafe { std::slice::from_raw_parts_mut(self.ptr, needed) });
                }

                self.unmap();
                let current_len = self.file.metadata()?.len() as usize;
                // Round up to 1 MiB granularity to avoid remapping on small resizes.
                let target = needed
                    .div_ceil(ALIGN_BYTES)
                    .saturating_mul(ALIGN_BYTES)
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

        /// Writes directly into the mapped SHM buffer without an intermediate frame copy.
        pub fn write_in_place<F: FnOnce(&mut [u8])>(
            &mut self,
            needed: usize,
            f: F,
        ) -> io::Result<()> {
            let dst = self.ensure_capacity(needed)?;
            f(dst);
            Ok(())
        }
    }

    impl Drop for MappedFrameWriter {
        fn drop(&mut self) {
            self.unmap();
            if let Some(name) = self.shm_name.take() {
                // SAFETY: `name` is a valid NUL-terminated POSIX shm name.
                // Any active reader retains its open fd/mapping until it drops.
                unsafe {
                    libc::shm_unlink(name.as_ptr());
                }
            } else if self.unlink_on_drop {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    /// Best-effort cleanup for a Selt POSIX shm frame slot URI (`shm:///selt-...`)
    /// or a fallback regular file directly inside `<temp_dir>/selt-frames-*`.
    /// Safe to call from the reader side after session close or sidecar crash/SIGKILL.
    pub fn cleanup_frame_slot(path: &str) {
        if let Some(name) = path.strip_prefix(SHM_URI_PREFIX) {
            if let Some(c_name) = validate_selt_shm_name(name) {
                // SAFETY: `c_name` is a validated, NUL-terminated Selt POSIX shm name.
                unsafe {
                    libc::shm_unlink(c_name.as_ptr());
                }
            }
            return;
        }
        let p = Path::new(path);
        if p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(p) else {
            return;
        };
        if !meta.file_type().is_file() || meta.file_type().is_symlink() {
            return;
        }
        let Some(parent) = p.parent() else {
            return;
        };
        let (Ok(canon_parent), Ok(canon_tmp)) = (
            std::fs::canonicalize(parent),
            std::fs::canonicalize(std::env::temp_dir()),
        ) else {
            return;
        };
        let is_selt_frames_dir = canon_parent.parent() == Some(canon_tmp.as_path())
            && canon_parent
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("selt-frames-"));
        if is_selt_frames_dir {
            let _ = std::fs::remove_file(p);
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
            let file = if let Some(name) =
                path.to_str().and_then(|s| s.strip_prefix(SHM_URI_PREFIX))
            {
                let c_name = validate_selt_shm_name(name).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid shm name")
                })?;
                #[cfg(target_os = "macos")]
                let fd =
                    unsafe { libc::shm_open(c_name.as_ptr(), libc::O_RDONLY, 0 as libc::c_uint) };
                #[cfg(not(target_os = "macos"))]
                let fd =
                    unsafe { libc::shm_open(c_name.as_ptr(), libc::O_RDONLY, 0 as libc::mode_t) };
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                #[cfg(unix)]
                // SAFETY: `fd` is a newly opened read-only descriptor.
                unsafe {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
                // SAFETY: `fd` is a newly opened read-only descriptor.
                unsafe { File::from_raw_fd(fd) }
            } else {
                OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(path)?
            };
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
pub use unix_mmap::{MappedFrameReader, MappedFrameWriter, cleanup_frame_slot};

#[cfg(not(unix))]
mod fallback_io {
    use super::*;

    pub struct MappedFrameWriter {
        path: PathBuf,
        buf: Vec<u8>,
        unlink_on_drop: bool,
    }

    impl MappedFrameWriter {
        pub fn open(path: PathBuf, initial_len: usize) -> io::Result<Self> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            Ok(Self {
                path,
                buf: vec![0; initial_len],
                unlink_on_drop: false,
            })
        }

        pub fn open_ram(
            fallback_dir: &Path,
            filename: &str,
            initial_len: usize,
        ) -> io::Result<Self> {
            let mut w = Self::open(fallback_dir.join(filename), initial_len)?;
            w.unlink_on_drop = true;
            Ok(w)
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

        /// Writes directly into the staging buffer and flushes to disk without an extra frame copy.
        pub fn write_in_place<F: FnOnce(&mut [u8])>(
            &mut self,
            needed: usize,
            f: F,
        ) -> io::Result<()> {
            self.buf.resize(needed, 0);
            f(&mut self.buf);
            std::fs::write(&self.path, &self.buf)
        }
    }

    impl Drop for MappedFrameWriter {
        fn drop(&mut self) {
            if self.unlink_on_drop {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    pub fn cleanup_frame_slot(_path: &str) {}

    pub struct MappedFrameReader {
        path: PathBuf,
        buf: Vec<u8>,
    }

    impl MappedFrameReader {
        pub fn open(path: &Path, needed: usize) -> io::Result<Self> {
            let mut this = Self {
                path: path.to_path_buf(),
                buf: Vec::new(),
            };
            let _ = this.slice(needed)?;
            Ok(this)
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
pub use fallback_io::{MappedFrameReader, MappedFrameWriter, cleanup_frame_slot};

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

    #[test]
    fn open_ram_roundtrips_resizes_and_cleans_up_on_drop() {
        let fallback =
            std::env::temp_dir().join(format!("selt-shm-ram-test-{}", uuid::Uuid::new_v4()));
        let small = vec![0x42u8; 64 * 1024];
        let mut writer =
            MappedFrameWriter::open_ram(&fallback, "slot-0.rgba", small.len()).unwrap();
        let initial_path = writer.path().to_path_buf();
        writer.write_full(&small).unwrap();

        let mut reader = MappedFrameReader::open(&initial_path, small.len()).unwrap();
        assert_eq!(reader.slice(small.len()).unwrap(), small.as_slice());

        // Grow past 4 MiB (initial macOS POSIX shm size) to exercise shm object rotation/resize.
        let big = vec![0x99u8; 5 * 1024 * 1024 + 128];
        writer.write_full(&big).unwrap();
        let resized_path = writer.path().to_path_buf();
        let mut reader2 = MappedFrameReader::open(&resized_path, big.len()).unwrap();
        assert_eq!(reader2.slice(big.len()).unwrap(), big.as_slice());

        drop(reader);
        drop(reader2);
        drop(writer);

        // Slot must no longer be openable after drop (unlinked from POSIX shm or filesystem).
        assert!(MappedFrameReader::open(&resized_path, 4096).is_err());
        if !resized_path.to_string_lossy().starts_with(SHM_URI_PREFIX) {
            assert!(!resized_path.exists());
        }
        let _ = std::fs::remove_dir_all(&fallback);
    }

    #[cfg(unix)]
    #[test]
    fn validate_selt_shm_name_accepts_valid_and_rejects_invalid() {
        assert!(unix_mmap::validate_selt_shm_name("/selt-deadbeef-1").is_some());
        assert!(unix_mmap::validate_selt_shm_name("/selt-A_9-z").is_some());
        assert!(unix_mmap::validate_selt_shm_name("/selt-123456789012345678901234").is_some());
        // Empty suffix, wrong prefix, traversal, slash, dot, NUL, and > 30 bytes must be rejected.
        assert!(unix_mmap::validate_selt_shm_name("/selt-").is_none());
        assert!(unix_mmap::validate_selt_shm_name("/other-123").is_none());
        assert!(unix_mmap::validate_selt_shm_name("selt-123").is_none());
        assert!(unix_mmap::validate_selt_shm_name("/selt-../etc").is_none());
        assert!(unix_mmap::validate_selt_shm_name("/selt-a/b").is_none());
        assert!(unix_mmap::validate_selt_shm_name("/selt-a.b").is_none());
        assert!(unix_mmap::validate_selt_shm_name("/selt-a\0b").is_none());
        assert!(unix_mmap::validate_selt_shm_name("/selt-1234567890123456789012345").is_none());

        let err = MappedFrameReader::open(Path::new("shm:///other-secret"), 16)
            .err()
            .expect("foreign shm URI must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn write_in_place_writes_rgba_bytes_readable_by_reader() {
        let fallback = std::env::temp_dir().join(format!(
            "selt-preview-shm-inplace-{}-{}",
            std::process::id(),
            crate::now_ms()
        ));
        let _ = std::fs::create_dir_all(&fallback);
        let mut writer = MappedFrameWriter::open_ram(&fallback, "inplace.rgba", 64).unwrap();
        let expected: Vec<u8> = (0u8..64).collect();
        writer
            .write_in_place(expected.len(), |dst| {
                dst.copy_from_slice(&expected);
            })
            .unwrap();
        let path = writer.path().to_path_buf();
        let mut reader = MappedFrameReader::open(&path, expected.len()).unwrap();
        assert_eq!(reader.slice(expected.len()).unwrap(), expected.as_slice());

        drop(reader);
        drop(writer);
        let _ = std::fs::remove_dir_all(&fallback);
    }
}
