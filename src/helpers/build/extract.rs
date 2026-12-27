//! Build phase helpers
//!
//! Archive extraction with explicit source and destination paths.
//! All functions take explicit inputs and return explicit outputs.
//!
//! ## Example
//!
//! ```rhai
//! fn build(src, out) {
//!     extract(src.release, WORK);
//!     let dir = join_path(WORK, "myapp-1.0");
//!     shell_in(dir, "./configure --prefix=" + out);
//!     shell_in(dir, "make -j" + JOBS);
//! }
//! ```

use crate::core::output;

use rhai::EvalAltResult;
use std::io::{BufRead, BufReader, Cursor, Read};
use std::path::{Component, Path, PathBuf};

// ============================================================================
// Native archive extraction (no external tools needed)
// ============================================================================

fn normalize_lexical(path: &Path) -> PathBuf {
    // Lexically normalize a path (no filesystem access). This is used to
    // validate link targets without following symlinks.
    let mut out = PathBuf::new();
    let mut has_root = false;

    for c in path.components() {
        match c {
            Component::Prefix(p) => {
                out.clear();
                out.push(p.as_os_str());
                has_root = true;
            }
            Component::RootDir => {
                out.push(Component::RootDir.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let popped = out
                    .components()
                    .next_back()
                    .is_some_and(|last| matches!(last, Component::Normal(_)));
                if popped {
                    out.pop();
                } else if !has_root {
                    // Preserve leading ".." for relative paths.
                    out.push("..");
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }

    out
}

fn ensure_no_symlink_components(dest: &Path, full_path: &Path) -> Result<(), Box<EvalAltResult>> {
    let mut verified = std::collections::HashSet::new();
    ensure_no_symlink_components_cached(dest, full_path, &mut verified)
}

fn ensure_no_symlink_components_cached(
    dest: &Path,
    full_path: &Path,
    verified_dirs: &mut std::collections::HashSet<PathBuf>,
) -> Result<(), Box<EvalAltResult>> {
    full_path.strip_prefix(dest).map_err(|_| {
        format!(
            "archive contains path outside destination: {}",
            full_path.display()
        )
    })?;

    // Include the destination and its ancestors: even a safe archive member
    // escapes if extraction creates its destination through an existing link.
    // Stop walking once we reach an already-verified non-symlink directory.
    let mut to_cache = Vec::new();
    for path in full_path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        if verified_dirs.contains(path) {
            break;
        }
        match std::fs::symlink_metadata(path) {
            Ok(md) if md.file_type().is_symlink() => {
                return Err(format!(
                    "archive extraction blocked: symlink in path component: {}",
                    path.display()
                )
                .into());
            }
            Ok(md) => {
                if md.file_type().is_dir() {
                    to_cache.push(path.to_path_buf());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "cannot inspect archive destination {}: {}",
                    path.display(),
                    e
                )
                .into());
            }
        }
    }
    for dir in to_cache {
        verified_dirs.insert(dir);
    }

    Ok(())
}

fn ensure_link_target_within_dest(
    dest: &Path,
    base: &Path,
    link_name: &Path,
) -> Result<(), Box<EvalAltResult>> {
    if link_name.is_absolute()
        || link_name
            .components()
            .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        return Err(format!(
            "tar contains unsafe link target (absolute): {}",
            link_name.display()
        )
        .into());
    }

    // Resolve relative to `base`, then ensure it stays within dest.
    let candidate = normalize_lexical(&base.join(link_name));
    let norm_dest = normalize_lexical(dest);
    if candidate.strip_prefix(&norm_dest).is_err() {
        return Err(format!(
            "tar contains unsafe link target (escapes dest): {} -> {}",
            base.display(),
            link_name.display()
        )
        .into());
    }

    Ok(())
}

/// An error with the ones below it: the tar error keeps the system's reason
/// (a full disk) in its source.
fn chain(error: &std::io::Error) -> String {
    let mut text = error.to_string();
    let mut below = std::error::Error::source(error);
    while let Some(source) = below {
        text.push_str(&format!(": {source}"));
        below = source.source();
    }
    text
}

/// Extract a tar archive with optional decompression
fn extract_tar<R: Read>(reader: R, dest: &Path) -> Result<(), Box<EvalAltResult>> {
    let mut archive = tar::Archive::new(reader);
    let mut verified_dirs = std::collections::HashSet::new();
    let mut folders = Vec::new();

    // Unpack with security checks
    for entry in archive
        .entries()
        .map_err(|e| format!("tar read error: {}", e))?
    {
        let mut entry = entry.map_err(|e| format!("tar entry error: {}", e))?;

        let path = entry
            .path()
            .map_err(|e| format!("tar path error: {}", e))?
            .into_owned();

        // Security: reject paths that could escape the destination
        if path.is_absolute()
            || path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(format!("tar contains unsafe path: {}", path.display()).into());
        }

        // Some archives contain a "." entry; treat it as a no-op.
        if path.as_os_str().is_empty() || path == Path::new(".") {
            continue;
        }

        let full_path = dest.join(&path);

        // Block tar "symlink swap" / link-based extraction escapes:
        // if any existing component is a symlink, writing through it could
        // escape `dest` even when `path` is syntactically safe.
        ensure_no_symlink_components_cached(dest, &full_path, &mut verified_dirs)?;

        // Validate link targets before extraction.
        let entry_type = entry.header().entry_type();
        if entry_type == tar::EntryType::Symlink || entry_type == tar::EntryType::Link {
            let link_name = entry
                .link_name()
                .map_err(|e| format!("tar link_name error: {}", e))?;
            if let Some(link_name) = link_name {
                // Symlink targets resolve from the link's directory; hardlink
                // targets name another archive member, relative to the root.
                let base = if entry_type == tar::EntryType::Link {
                    dest
                } else {
                    full_path.parent().unwrap_or(dest)
                };
                ensure_link_target_within_dest(dest, base, &link_name)?;
                if entry_type == tar::EntryType::Link {
                    ensure_no_symlink_components_cached(
                        dest,
                        &dest.join(&link_name),
                        &mut verified_dirs,
                    )?;
                } else {
                    verified_dirs.remove(&full_path);
                }
            } else {
                return Err(format!(
                    "tar contains {} without link target: {}",
                    if entry_type == tar::EntryType::Symlink {
                        "symlink"
                    } else {
                        "hardlink"
                    },
                    path.display()
                )
                .into());
            }
        }

        // A folder gets its permissions after the last entry, as tar does it:
        // one that is read-only would refuse the files listed after it.
        if entry_type == tar::EntryType::Directory {
            std::fs::create_dir_all(&full_path)
                .map_err(|e| format!("cannot create directory {}: {}", full_path.display(), e))?;
            folders.push((full_path, entry));
            continue;
        }

        // `full_path`'s ancestors were checked above.
        if let Some(parent) = full_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create directory {}: {}", parent.display(), e))?;
        }

        // Hardlinks must be created relative to the destination root, which
        // only `unpack_in` does; `unpack` would resolve them from the cwd.
        if entry_type == tar::EntryType::Link {
            let unpacked = entry
                .unpack_in(dest)
                .map_err(|e| format!("unpack error for {}: {}", path.display(), chain(&e)))?;
            if !unpacked {
                return Err(format!("tar contains unsafe path: {}", path.display()).into());
            }
        } else {
            entry
                .unpack(&full_path)
                .map_err(|e| format!("unpack error for {}: {}", path.display(), chain(&e)))?;
        }
    }

    // The deepest first: a folder that may not be searched closes its own.
    folders.sort_by(|a, b| b.0.cmp(&a.0));
    for (path, mut folder) in folders {
        folder
            .unpack(&path)
            .map_err(|e| format!("unpack error for {}: {}", path.display(), chain(&e)))?;
    }

    Ok(())
}

/// Supported archive formats: canonical name, accepted aliases and suffixes.
const FORMATS: [(&str, &[&str], &[&str]); 8] = [
    ("tar.gz", &["tgz"], &[".tar.gz", ".tgz"]),
    ("tar.xz", &["txz"], &[".tar.xz", ".txz"]),
    ("tar.bz2", &["tbz2"], &[".tar.bz2", ".tbz2"]),
    ("tar.zst", &["tzst"], &[".tar.zst", ".tzst"]),
    ("zip", &[], &[".zip"]),
    ("tar", &[], &[".tar"]),
    ("apk", &[], &[".apk"]),
    ("deb", &[], &[".deb"]),
];

/// Extract a tar archive, decompressed as `format` names.
fn extract_tar_file(
    archive_path: &Path,
    dest: &Path,
    format: &str,
) -> Result<(), Box<EvalAltResult>> {
    let file = crate::helpers::confine::open_read(archive_path)
        .map_err(|e| format!("cannot open {}: {}", archive_path.display(), e))?;
    let reader = BufReader::with_capacity(512 * 1024, file);
    match format {
        // The readers of several members: pbzip2 and the like write an
        // archive in pieces.
        "tar.gz" => extract_tar(flate2::read::MultiGzDecoder::new(reader), dest),
        "tar.xz" => extract_tar(xz2::read::XzDecoder::new_multi_decoder(reader), dest),
        "tar.bz2" => extract_tar(bzip2::read::MultiBzDecoder::new(reader), dest),
        "tar.zst" => extract_tar(
            zstd::stream::read::Decoder::new(reader)
                .map_err(|e| format!("zstd init error: {}", e))?,
            dest,
        ),
        _ => extract_tar(reader, dest),
    }
}

/// Extract an Alpine APK package.
///
/// APK packages are not a single tar.gz stream; they are concatenated gzip
/// members (signature/control/data tar streams). We must iterate each gzip
/// member and unpack every tar payload.
fn extract_apk(archive_path: &Path, dest: &Path) -> Result<(), Box<EvalAltResult>> {
    let file = crate::helpers::confine::open_read(archive_path)
        .map_err(|e| format!("cannot open {}: {}", archive_path.display(), e))?;
    let mut source = BufReader::with_capacity(512 * 1024, file);

    let mut extracted_members = 0usize;
    while !source
        .fill_buf()
        .map_err(|e| format!("cannot read {}: {}", archive_path.display(), e))?
        .is_empty()
    {
        let mut gz = flate2::bufread::GzDecoder::new(source);
        let mut tar_bytes = Vec::new();
        gz.read_to_end(&mut tar_bytes)
            .map_err(|e| format!("apk gzip stream decode failed: {}", e))?;
        source = gz.into_inner();

        if tar_bytes.is_empty() {
            break;
        }

        extract_tar(Cursor::new(tar_bytes), dest)?;
        extracted_members += 1;
    }

    if extracted_members == 0 {
        return Err(format!(
            "apk extraction failed for '{}': no gzip members extracted",
            archive_path.display()
        )
        .into());
    }

    Ok(())
}

/// Extract a Debian package.
///
/// A deb is an `ar` archive with `debian-binary`, `control.tar.*` and
/// `data.tar.*` members. Only `data.tar.gz`, `data.tar.xz` and `data.tar.zst`
/// are unpacked; the control files are ignored. The data tar is unpacked with
/// the same path checks as the tar path, so the same unsafe paths, link
/// targets and symlink swaps are refused. No ar dependency: the members here
/// have short names, so a small reader is enough.
fn extract_deb(archive_path: &Path, dest: &Path) -> Result<(), Box<EvalAltResult>> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = crate::helpers::confine::open_read(archive_path)
        .map_err(|e| format!("cannot open {}: {}", archive_path.display(), e))?;
    let total = file
        .metadata()
        .map_err(|e| format!("cannot inspect {}: {}", archive_path.display(), e))?
        .len();

    let mut magic = [0u8; 8];
    file.read_exact(&mut magic)
        .map_err(|e| format!("deb read error for {}: {}", archive_path.display(), e))?;
    if &magic != b"!<arch>\n" {
        return Err(format!(
            "not a deb file (ar magic missing): {}",
            archive_path.display()
        )
        .into());
    }

    // A deb holds three members; a corrupt header must not loop forever.
    const MAX_MEMBERS: usize = 32;
    let mut data: Option<(u64, u64, String)> = None;
    let mut members = 0usize;
    loop {
        let mut header = [0u8; 60];
        match file.read_exact(&mut header) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => {
                return Err(format!("deb read error for {}: {}", archive_path.display(), e).into());
            }
        }
        members += 1;
        if members > MAX_MEMBERS {
            return Err(format!(
                "deb has too many members (over {MAX_MEMBERS}): {} is corrupt, fetch it again",
                archive_path.display()
            )
            .into());
        }
        if &header[58..60] != b"`\n" {
            return Err(format!(
                "deb member header is corrupt: {} is corrupt, fetch it again",
                archive_path.display()
            )
            .into());
        }
        let name = String::from_utf8_lossy(&header[0..16])
            .trim()
            .trim_end_matches('/')
            .to_owned();
        let size_text = String::from_utf8_lossy(&header[48..58]).trim().to_owned();
        let size: u64 = size_text.parse().map_err(|_| {
            format!(
                "deb member {name:?} has a bad size: {} is corrupt, fetch it again",
                archive_path.display()
            )
        })?;
        // The member must fit in what is left of the file.
        let at = file
            .stream_position()
            .map_err(|e| format!("deb read error for {}: {}", archive_path.display(), e))?;
        if size > total.saturating_sub(at) {
            return Err(format!(
                "deb member {name:?} is larger than the archive: {} is corrupt, fetch it again",
                archive_path.display()
            )
            .into());
        }
        if name == "debian-binary" || name.starts_with("control.tar") {
            // Ignored: the version stamp and the package scripts and metadata.
            // Package scripts never run.
        } else if name.starts_with("data.tar") {
            if data.is_some() {
                return Err(format!(
                    "deb has two data archives: {} is corrupt, fetch it again",
                    archive_path.display()
                )
                .into());
            }
            let kind = if name.ends_with(".gz") {
                "gz"
            } else if name.ends_with(".xz") {
                "xz"
            } else if name.ends_with(".zst") || name.ends_with(".zstd") {
                "zst"
            } else {
                return Err(format!(
                    "deb data {name:?} is not data.tar.gz, data.tar.xz or data.tar.zst: {}",
                    archive_path.display()
                )
                .into());
            };
            data = Some((at, size, kind.to_owned()));
        } else {
            return Err(format!(
                "deb member {name:?} is not debian-binary, control.tar.* or data.tar.*: {} is corrupt, fetch it again",
                archive_path.display()
            )
            .into());
        }
        // Members are padded to an even byte.
        let next = at + size + (size % 2);
        file.seek(SeekFrom::Start(next))
            .map_err(|e| format!("deb read error for {}: {}", archive_path.display(), e))?;
    }

    let Some((at, size, kind)) = data else {
        return Err(format!(
            "deb has no data.tar.* member: {} is corrupt, fetch it again",
            archive_path.display()
        )
        .into());
    };
    file.seek(SeekFrom::Start(at))
        .map_err(|e| format!("deb read error for {}: {}", archive_path.display(), e))?;
    let member = BufReader::with_capacity(512 * 1024, file.take(size));
    match kind.as_str() {
        "gz" => extract_tar(flate2::read::MultiGzDecoder::new(member), dest),
        "xz" => extract_tar(xz2::read::XzDecoder::new_multi_decoder(member), dest),
        "zst" => extract_tar(
            zstd::stream::read::Decoder::new(member)
                .map_err(|e| format!("zstd init error: {}", e))?,
            dest,
        ),
        _ => unreachable!(),
    }
}

/// Extract a zip archive
fn extract_zip(archive_path: &Path, dest: &Path) -> Result<(), Box<EvalAltResult>> {
    let file = crate::helpers::confine::open_read(archive_path)
        .map_err(|e| format!("cannot open {}: {}", archive_path.display(), e))?;

    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("zip read error: {}", e))?;
    let mut verified_dirs = std::collections::HashSet::new();

    for i in 0..archive.len() {
        let mut file = archive
            .by_index(i)
            .map_err(|e| format!("zip entry error: {}", e))?;

        let raw_name = String::from_utf8_lossy(file.name_raw()).into_owned();
        let path = file
            .enclosed_name()
            .ok_or_else(|| format!("zip contains unsafe path: {raw_name}"))?;
        if path.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(format!("zip contains unsafe path: {raw_name}").into());
        }
        let outpath = dest.join(path);
        ensure_no_symlink_components_cached(dest, &outpath, &mut verified_dirs)?;

        // Zip stores a symlink as a member whose mode says so and whose data
        // is the target; extract it as a link, like tar, not as a text file.
        let is_symlink = file
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000);
        if file.is_dir() {
            std::fs::create_dir_all(&outpath)
                .map_err(|e| format!("cannot create directory {}: {}", outpath.display(), e))?;
        } else if is_symlink {
            let mut target = String::new();
            file.read_to_string(&mut target).map_err(|e| {
                format!("zip symlink target error for {}: {}", outpath.display(), e)
            })?;
            let target = PathBuf::from(target);
            ensure_link_target_within_dest(dest, outpath.parent().unwrap_or(dest), &target)?;
            if let Some(parent) = outpath.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create directory {}: {}", parent.display(), e))?;
            }
            std::os::unix::fs::symlink(&target, &outpath)
                .map_err(|e| format!("cannot create symlink {}: {}", outpath.display(), e))?;
        } else {
            if let Some(parent) = outpath.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create directory {}: {}", parent.display(), e))?;
            }

            let mut outfile = std::fs::File::create(&outpath)
                .map_err(|e| format!("cannot create {}: {}", outpath.display(), e))?;
            std::io::copy(&mut file, &mut outfile)
                .map_err(|e| format!("write error for {}: {}", outpath.display(), e))?;

            {
                use std::os::unix::fs::PermissionsExt;
                // Same rule as tar extraction: permission bits only, no setuid/setgid/sticky.
                if let Some(mode) = file.unix_mode() {
                    std::fs::set_permissions(
                        &outpath,
                        std::fs::Permissions::from_mode(mode & 0o777),
                    )
                    .map_err(|e| {
                        format!("cannot set permissions for {}: {}", outpath.display(), e)
                    })?;
                }
            }
        }
    }

    Ok(())
}

// ============================================================================
// Public API
// ============================================================================

/// Detect archive format from filename extension
fn detect_format(archive: &str) -> Option<&'static str> {
    let path = archive.to_lowercase();
    FORMATS
        .iter()
        .find(|(_, _, suffixes)| suffixes.iter().any(|suffix| path.ends_with(suffix)))
        .map(|(name, _, _)| *name)
}

/// Detect the format from the first bytes, for files without a known ending
/// (an `--input NAME=FILE` is staged as `/inputs/NAME`). Compressed data is
/// taken as a compressed tar; an `.apk` looks like tar.gz here.
fn sniff_format(archive: &str) -> Option<&'static str> {
    let mut file = crate::helpers::confine::open_read(Path::new(archive)).ok()?;
    let mut head = [0u8; 262];
    let mut n = 0;
    while n < head.len() {
        match file.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => return None,
        }
    }
    let head = &head[..n];
    if head.starts_with(&[0x1f, 0x8b]) {
        Some("tar.gz")
    } else if head.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0]) {
        Some("tar.xz")
    } else if head.starts_with(b"BZh") {
        Some("tar.bz2")
    } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Some("tar.zst")
    } else if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
        Some("zip")
    } else if head.starts_with(b"!<arch>\n") {
        Some("deb")
    } else if head.len() >= 262 && &head[257..262] == b"ustar" {
        Some("tar")
    } else {
        None
    }
}

/// Extract an archive to a specific destination.
///
/// The format comes from the filename ending. When the ending tells nothing
/// (a file given with `--input NAME=FILE` has none), the content decides:
/// gzip, xz, bzip2 and zstd are taken as compressed tars, plus zip, deb and
/// plain tar. An `.apk` without its ending looks like tar.gz: name it with
/// [`extract_with_format`].
/// Supports every format in [`FORMATS`].
///
/// Uses native Rust libraries - no external tools required.
///
/// # Example
/// ```rhai
/// extract("/tmp/foo-1.0.tar.gz", "/tmp/build");
/// ```
pub fn extract(archive: &str, dest: &str) -> Result<(), Box<EvalAltResult>> {
    let format = detect_format(archive)
        .or_else(|| sniff_format(archive))
        .ok_or_else(|| format!("cannot detect archive format: {}", archive))?;

    extract_with_format(archive, dest, format)
}

/// Extract an archive to a specific destination with explicit format.
///
/// Uses native Rust libraries - no external tools required.
///
/// # Example
/// ```rhai
/// extract_with_format("/tmp/archive", "/tmp/build", "tar.gz");
/// ```
pub fn extract_with_format(
    archive: &str,
    dest: &str,
    format: &str,
) -> Result<(), Box<EvalAltResult>> {
    let archive_path = Path::new(archive);
    let dest_path = Path::new(dest);

    ensure_no_symlink_components(dest_path, dest_path)?;
    // Create destination directory if needed, after validating existing
    // ancestors; below the run's directories in a host run.
    crate::helpers::confine::mkdir_all(dest_path)
        .map_err(|e| format!("cannot create destination directory: {}", e))?;

    let filename = archive_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "archive".to_string());

    let progress =
        crate::helpers::internal::progress::Spinner::new(&format!("extracting {filename}"));

    let requested = format.to_lowercase();
    let canonical = FORMATS
        .iter()
        .find(|(name, aliases, _)| *name == requested || aliases.contains(&requested.as_str()))
        .map(|(name, _, _)| *name)
        .ok_or_else(|| format!("unknown archive format: {}", format))?;
    let result = match canonical {
        "zip" => extract_zip(archive_path, dest_path),
        "apk" => extract_apk(archive_path, dest_path),
        "deb" => extract_deb(archive_path, dest_path),
        tar => extract_tar_file(archive_path, dest_path, tar),
    };

    drop(progress);

    result?;
    output::detail(&format!("extracted {} to {}", filename, dest));
    Ok(())
}
