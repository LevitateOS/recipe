//! Filesystem primitives the coordinator's stores and the image builder share.
//!
//! Each rule has one implementation here: open without following links,
//! private directories, removable trees, leases and bounded hashed copies.

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Open `path` for reading without following a final symlink or blocking on a
/// FIFO, and require a regular file.
pub fn open_regular(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    if !file.metadata()?.is_file() {
        bail!("not a regular file: {}", path.display());
    }
    Ok(file)
}

/// Create `path` and every missing folder above it, each readable by
/// everyone whatever the umask; folders that exist stay as they are.
pub fn shared_dir(path: &Path) -> Result<()> {
    let missing: Vec<&Path> = path
        .ancestors()
        .take_while(|folder| !folder.as_os_str().is_empty() && !folder.exists())
        .collect();
    for folder in missing.into_iter().rev() {
        match fs::create_dir(folder) {
            Ok(()) => fs::set_permissions(folder, fs::Permissions::from_mode(0o755))?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("creating {}", folder.display()));
            }
        }
    }
    Ok(())
}

/// Create or empty `path` for writing, readable by everyone whatever the
/// umask, without following a link.
pub fn shared_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("writing {}", path.display()))?;
    file.set_permissions(fs::Permissions::from_mode(0o644))?;
    Ok(file)
}

/// Add `lines` to the log at `path`, which everyone may read. A last line a
/// crash cut off is ended first, so it does not swallow the first new one.
/// Returns the log's length.
pub fn append_log(path: &Path, lines: &[u8]) -> Result<u64> {
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("writing {}", path.display()))?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || std::os::unix::fs::MetadataExt::uid(&metadata) != unsafe { libc::geteuid() }
    {
        bail!("{} is not a regular file of this user", path.display());
    }
    if metadata.permissions().mode() & 0o777 != 0o644 {
        file.set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    let mut bytes = Vec::with_capacity(lines.len() + 1);
    if metadata.len() > 0 {
        let mut last = [0u8];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if last != *b"\n" {
            bytes.push(b'\n');
        }
    }
    bytes.extend_from_slice(lines);
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok(metadata.len() + bytes.len() as u64)
}

/// Open (optionally creating) a private 0600 lease file, without following links.
pub fn open_lease(path: &Path, create: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        bail!("lease is not a regular file: {}", path.display());
    }
    Ok(file)
}

/// Create `path` as a 0700 directory, or accept an existing real directory
/// (never a symlink to one). With `durable`, the parent is fsynced after creation.
pub fn private_dir(path: &Path, durable: bool) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {
            if durable {
                File::open(path.parent().context("private directory has no parent")?)?
                    .sync_all()?;
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if fs::symlink_metadata(path)?.file_type().is_dir() {
                Ok(())
            } else {
                bail!("not a real directory: {}", path.display())
            }
        }
        Err(error) => Err(error.into()),
    }
}

/// Make every directory under `path` owner-writable so the tree can be removed.
/// Links are never followed, by descriptor: each directory is opened with
/// `O_NOFOLLOW` below the one before and changed through that descriptor, so
/// a tree another process is still changing cannot redirect it. Best effort:
/// removal reports what still fails.
pub fn make_removable(path: &Path) {
    let Ok(name) = cstring(path.as_os_str().as_encoded_bytes()) else {
        return;
    };
    let Ok(fd) = check(unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    }) else {
        return;
    };
    let _ = removable(unsafe { OwnedFd::from_raw_fd(fd) });
}

fn removable(directory: OwnedFd) -> std::io::Result<()> {
    let _ = chmod_fd(directory.as_fd(), 0o700);
    let readable = openat(
        directory.as_fd(),
        c".",
        libc::O_RDONLY | libc::O_DIRECTORY,
        0,
    )?;
    for name in list_at(readable.as_fd())? {
        let Ok((child, metadata)) = lstat_at(readable.as_fd(), &name) else {
            continue;
        };
        if metadata.is_dir() {
            let _ = removable(child);
        }
    }
    Ok(())
}

// ============================================================================
// Descriptor walks: each step opens one name below an open directory, never
// following a link, so a tree another process writes cannot redirect it.
// ============================================================================

/// `bytes` as a C string (an interior NUL is EINVAL).
pub(crate) fn cstring(bytes: &[u8]) -> std::io::Result<CString> {
    CString::new(bytes).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))
}

/// A libc return value, or the error it reported.
pub(crate) fn check(result: libc::c_int) -> std::io::Result<libc::c_int> {
    if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

/// `openat(dir, name, flags | O_CLOEXEC, mode)`.
pub(crate) fn openat(
    dir: BorrowedFd<'_>,
    name: &CStr,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> std::io::Result<OwnedFd> {
    let fd = check(unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC,
            mode as libc::c_uint,
        )
    })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Open what is at `path` itself, a link included, as an `O_PATH` descriptor:
/// it names the inode without reading it.
///
/// Not `OpenOptions::custom_flags`, which drops the access-mode bits: musl,
/// which the released program is built for, counts `O_PATH` among them.
pub(crate) fn open_path(path: &Path) -> std::io::Result<File> {
    let name = cstring(path.as_os_str().as_encoded_bytes())?;
    let fd = check(unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    })?;
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Open the directory `path` itself for reading, refusing a final link.
pub(crate) fn open_dir(path: &Path) -> std::io::Result<OwnedFd> {
    let name = cstring(path.as_os_str().as_encoded_bytes())?;
    let fd = check(unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Open the directory `name` below `dir` for reading, never through a link.
pub(crate) fn open_dir_at(dir: BorrowedFd<'_>, name: &CStr) -> std::io::Result<OwnedFd> {
    openat(
        dir,
        name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        0,
    )
}

/// The entry `name` below `dir` itself (`O_PATH | O_NOFOLLOW`: a link is the
/// link) and its metadata, read from that descriptor.
pub(crate) fn lstat_at(
    dir: BorrowedFd<'_>,
    name: &CStr,
) -> std::io::Result<(OwnedFd, fs::Metadata)> {
    let fd = openat(dir, name, libc::O_PATH | libc::O_NOFOLLOW, 0)?;
    let metadata = File::from(fd.try_clone()?).metadata()?;
    Ok((fd, metadata))
}

/// Open the regular file `name` below `dir` for reading: never through a
/// link, never blocking on a FIFO, and checked by `fstat` after the open.
pub(crate) fn open_regular_at(dir: BorrowedFd<'_>, name: &CStr) -> std::io::Result<File> {
    let file = File::from(openat(
        dir,
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )?);
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// The names in an open directory, without `.` and `..`, in byte order.
pub(crate) fn list_at(dir: BorrowedFd<'_>) -> std::io::Result<Vec<CString>> {
    let copy = check(unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) })?;
    let stream = unsafe { libc::fdopendir(copy) };
    if stream.is_null() {
        let error = std::io::Error::last_os_error();
        unsafe { libc::close(copy) };
        return Err(error);
    }
    // A duplicate shares the offset: start from the beginning.
    unsafe { libc::rewinddir(stream) };
    let mut names = Vec::new();
    let result = loop {
        unsafe { *libc::__errno_location() = 0 };
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            let errno = unsafe { *libc::__errno_location() };
            break if errno == 0 {
                Ok(())
            } else {
                Err(std::io::Error::from_raw_os_error(errno))
            };
        }
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            names.push(name.to_owned());
        }
    };
    unsafe { libc::closedir(stream) };
    names.sort();
    result.map(|()| names)
}

/// Open `relative` inside the directory `root` as if `root` were `/`:
/// `openat2(RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS)`, so every link on the
/// way, absolute or with `..`, is resolved against `root` and never leads out
/// of it. For a root that is a whole system (a system change's target), whose
/// own links say where its files are.
pub(crate) fn open_in_root(
    root: &Path,
    relative: &str,
    flags: libc::c_int,
) -> std::io::Result<OwnedFd> {
    let resolve = libc::RESOLVE_IN_ROOT | libc::RESOLVE_NO_MAGICLINKS;
    open_resolved(root, relative, flags, resolve)
}

/// Open `relative` below the directory `base` through no link at all:
/// `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`; a link on the way fails
/// with `ELOOP`. For a path whose folders others than root may change.
pub(crate) fn open_without_links(
    base: &Path,
    relative: &str,
    flags: libc::c_int,
) -> std::io::Result<OwnedFd> {
    let resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS;
    open_resolved(base, relative, flags, resolve)
}

/// Open `relative` below the directory `base`, following every link on the
/// way as the kernel does, but never out of `base`:
/// `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV)`. A
/// step that would leave `base` (an absolute link, `..` above it, a link to
/// a folder that leads out, another filesystem) fails with `EXDEV`; a
/// dangling link with `ENOENT`; a loop with `ELOOP`. For a tree whose links
/// must stay inside it (a package's output).
pub(crate) fn open_beneath(
    base: &Path,
    relative: &str,
    flags: libc::c_int,
) -> std::io::Result<OwnedFd> {
    let resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_MAGICLINKS | libc::RESOLVE_NO_XDEV;
    open_resolved(base, relative, flags, resolve)
}

fn open_resolved(
    base: &Path,
    relative: &str,
    flags: libc::c_int,
    resolve: u64,
) -> std::io::Result<OwnedFd> {
    let dir = open_dir(base)?;
    let name = cstring(relative.as_bytes())?;
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.resolve = resolve;
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir.as_raw_fd(),
            name.as_ptr(),
            &how as *const libc::open_how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
}

/// The target of the link an `O_PATH | O_NOFOLLOW` descriptor names.
pub(crate) fn read_link_fd(link: BorrowedFd<'_>) -> std::io::Result<PathBuf> {
    let mut buffer = vec![0u8; libc::PATH_MAX as usize];
    let length = unsafe {
        libc::readlinkat(
            link.as_raw_fd(),
            c"".as_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    if length < 0 {
        return Err(std::io::Error::last_os_error());
    }
    buffer.truncate(length as usize);
    Ok(PathBuf::from(
        <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(buffer),
    ))
}

/// Change the mode of the inode an (`O_PATH`) descriptor names, which the
/// caller has checked is not a link: `fchmodat2(fd, "", AT_EMPTY_PATH)`
/// (Linux 6.6), else `chmod` of its `/proc/self/fd` entry, which applies to
/// that inode.
pub(crate) fn chmod_fd(fd: BorrowedFd<'_>, mode: u32) -> std::io::Result<()> {
    const SYS_FCHMODAT2: libc::c_long = 452;
    let changed = unsafe {
        libc::syscall(
            SYS_FCHMODAT2,
            fd.as_raw_fd(),
            c"".as_ptr(),
            mode as libc::mode_t,
            libc::AT_EMPTY_PATH,
        )
    };
    if changed == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if !matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL)) {
        return Err(error);
    }
    let path = cstring(format!("/proc/self/fd/{}", fd.as_raw_fd()).as_bytes())?;
    check(unsafe { libc::chmod(path.as_ptr(), mode as libc::mode_t) })
        .map(drop)
        .map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("cannot change a mode by descriptor (needs Linux 6.6 or /proc): {error}"),
            )
        })
}

/// Copy at most `maximum` bytes from `input` to `output`, returning the byte
/// count and sha256 hex. Exceeding the bound or a cancellation request fails.
pub fn copy_hashed(
    input: &mut impl Read,
    output: &mut impl Write,
    maximum: u64,
) -> Result<(u64, String)> {
    let mut buffer = vec![0u8; 64 * 1024];
    let mut count = 0u64;
    let mut hash = Sha256::new();
    loop {
        crate::cancellation::check()?;
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        count = count
            .checked_add(read as u64)
            .filter(|count| *count <= maximum)
            .with_context(|| format!("copy exceeds its bound of {maximum} bytes"))?;
        hash.update(&buffer[..read]);
        output.write_all(&buffer[..read])?;
    }
    Ok((count, hex::encode(hash.finalize())))
}

/// Make `output` a copy-on-write clone of all of `input` (`FICLONE`): a new
/// inode whose data extents are shared until either side writes. Returns
/// false, leaving `output` unchanged, when this pair of files cannot be cloned
/// (another filesystem, or one without reflinks).
pub fn reflink(input: &File, output: &File) -> Result<bool> {
    // SAFETY: both descriptors are open for the duration of the call.
    if unsafe { libc::ioctl(output.as_raw_fd(), libc::FICLONE, input.as_raw_fd()) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL | libc::ENOTTY | libc::ENOSYS) => {
            Ok(false)
        }
        _ => Err(error).context("cannot clone file data"),
    }
}

/// Copy the regular file `source` to the new file `dest` (mode 0600; callers
/// set the final mode): a reflink where the filesystem can, else a plain copy.
pub fn copy_reflink(source: &Path, dest: &Path) -> Result<()> {
    let mut input = open_regular(source)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dest)
        .with_context(|| format!("cannot create {}", dest.display()))?;
    if !reflink(&input, &output)? {
        std::io::copy(&mut input, &mut output)?;
    }
    Ok(())
}

/// Like [`copy_hashed`] from the start of `input` into an empty `output`
/// (open for reading and writing), but clone the data when the filesystem can
/// and hash the clone, read back through `output`, instead of writing a second
/// copy. Either way the returned digest describes exactly the
/// bytes `output` now holds, which a later change of `input` cannot alter.
pub fn snapshot_hashed(input: &mut File, output: &mut File, maximum: u64) -> Result<(u64, String)> {
    if input.metadata()?.len() <= maximum && reflink(input, output)? {
        output.seek(SeekFrom::Start(0))?;
        let hashed = copy_hashed(output, &mut std::io::sink(), maximum)?;
        output.seek(SeekFrom::End(0))?;
        return Ok(hashed);
    }
    copy_hashed(input, output, maximum)
}

/// Start writing `file`'s dirty pages back without waiting, so that a later
/// fsync of a whole batch overlaps their I/O instead of serializing it. Only a
/// hint: the fsync still provides the guarantee.
pub fn start_writeback(file: &File) {
    // SAFETY: plain syscall on an open descriptor; failure only loses the hint.
    unsafe {
        libc::sync_file_range(file.as_raw_fd(), 0, 0, libc::SYNC_FILE_RANGE_WRITE);
    }
}

/// Write back every dirty page of the filesystem holding `path` and wait for
/// it (`syncfs`). Unlike [`sync_files`] this also waits for other writers'
/// data on that filesystem: for a caller that must not start work while the
/// disk is still busy with a large tree it has just written.
pub fn sync_filesystem(path: &Path) -> Result<()> {
    let directory = File::open(path)
        .with_context(|| format!("cannot open {} to flush its filesystem", path.display()))?;
    // SAFETY: plain syscall on an open descriptor.
    if unsafe { libc::syncfs(directory.as_raw_fd()) } != 0 {
        bail!(
            "cannot flush the filesystem holding {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

/// Paths opened at once by [`sync_files`] and [`sync_new_directories`].
const SYNC_CHUNK: usize = 512;

/// Make the data and metadata of these regular files durable as a batch, and
/// only these: never the whole filesystem, so a busy neighbour's dirty data
/// does not lengthen the wait. Per chunk, every file's final mode (if given)
/// is applied and its writeback started before any wait, then all data is
/// awaited, and only then is each file fsynced: the first fsync commits the
/// journal for the whole chunk and the rest find nothing left to commit
/// ([`fsync_each`]). A file left unreadable to its owner by its mode is still
/// synced.
pub fn sync_files(files: &[(&Path, Option<u32>)]) -> Result<()> {
    for chunk in files.chunks(SYNC_CHUNK) {
        let opened = chunk
            .iter()
            .map(|(path, mode)| {
                let file = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(path)
                    .with_context(|| format!("cannot open {} to sync it", path.display()))?;
                if let Some(mode) = mode {
                    file.set_permissions(fs::Permissions::from_mode(*mode))?;
                }
                start_writeback(&file);
                Ok(file)
            })
            .collect::<Result<Vec<_>>>()?;
        for file in &opened {
            // SAFETY: plain syscall on an open descriptor; fsync below is
            // what guarantees durability, this only orders the waits.
            unsafe {
                libc::sync_file_range(
                    file.as_raw_fd(),
                    0,
                    0,
                    libc::SYNC_FILE_RANGE_WAIT_BEFORE
                        | libc::SYNC_FILE_RANGE_WRITE
                        | libc::SYNC_FILE_RANGE_WAIT_AFTER,
                );
            }
        }
        fsync_each(&opened)?;
    }
    Ok(())
}

/// fsyncs waited for at once by [`fsync_each`].
const FSYNC_THREADS: usize = 64;

/// fsync every one of these files, up to [`FSYNC_THREADS`] at once. On XFS
/// and ext4 an fsync that finds nothing left to commit still sends the disk a
/// cache flush and waits for it, one after another in a plain loop; the kernel
/// joins those that wait together. The threads only wait, so their number has
/// nothing to do with CPU cores. Ok only after every fsync succeeded; the
/// caller's thread works too, so it does them all where no other can start.
fn fsync_each(files: &[File]) -> std::io::Result<()> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let work = || {
        while let Some(file) = files.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
            file.sync_all()?;
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        let threads: Vec<_> = (1..files.len().min(FSYNC_THREADS))
            .map_while(|_| std::thread::Builder::new().spawn_scoped(scope, work).ok())
            .collect();
        threads.into_iter().fold(work(), |result, thread| {
            result.and(thread.join().expect("the fsync thread panicked"))
        })
    })
}

/// Make a new tree's directories durable, each given children before
/// parents with the mtime and mode to apply first (None keeps both). As in
/// [`sync_files`], a chunk's changes all precede its first fsync, so the
/// chunk costs one journal commit; the descriptors are opened before the
/// modes change, so a directory left unreadable to its owner is still synced.
pub fn sync_new_directories(
    directories: &[(&Path, Option<(u32, std::time::SystemTime)>)],
) -> Result<()> {
    for chunk in directories.chunks(SYNC_CHUNK) {
        let opened = chunk
            .iter()
            .map(|(path, change)| {
                let directory = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(path)
                    .with_context(|| format!("cannot open directory {}", path.display()))?;
                if let Some((mode, modified)) = change {
                    directory.set_modified(*modified)?;
                    directory.set_permissions(fs::Permissions::from_mode(*mode))?;
                }
                Ok(directory)
            })
            .collect::<Result<Vec<_>>>()?;
        for directory in &opened {
            directory.sync_all()?;
        }
    }
    Ok(())
}

/// Make these directories' entries durable, in the order given (children
/// before parents when a new tree is being committed).
pub fn sync_directories(directories: &[&Path]) -> Result<()> {
    for directory in directories {
        File::open(directory)
            .and_then(|directory| directory.sync_all())
            .with_context(|| format!("cannot sync directory {}", directory.display()))?;
    }
    Ok(())
}
