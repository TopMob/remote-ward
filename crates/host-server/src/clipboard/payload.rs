use super::{Kind, Meta};
use clipboard_win::{formats::*, is_format_avail, raw, seq_num, Clipboard};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::num::NonZeroU32;
use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use windows::{
    core::PCWSTR,
    Win32::{Foundation::HANDLE, Storage::FileSystem::*},
};

const MIB: usize = 1024 * 1024;
const WIRE: usize = 20 * MIB;
const FILE_COUNT: usize = 64;
const IO_CHUNK: usize = 64 * 1024;
const DISALLOWED_FILE_ATTRS: u32 = FILE_ATTRIBUTE_DIRECTORY.0
    | FILE_ATTRIBUTE_REPARSE_POINT.0
    | FILE_ATTRIBUTE_OFFLINE.0
    | FILE_ATTRIBUTE_RECALL_ON_OPEN.0
    | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0;

fn limit(kind: Kind) -> usize {
    match kind {
        Kind::Text => MIB,
        Kind::Files => 100 * MIB,
        Kind::Dib | Kind::DibV5 => 128 * MIB,
    }
}

pub(super) fn allowed(meta: Meta, files: bool) -> bool {
    meta.id != 0
        && (files || meta.kind != Kind::Files)
        && meta.size > 0
        && meta.size <= meta.raw
        && meta.raw as usize <= limit(meta.kind)
        && meta.size as usize <= WIRE
}

pub(super) fn pack(kind: Kind, raw: Vec<u8>, id: u64, base: u64) -> Option<(Meta, Vec<u8>)> {
    if raw.is_empty() || raw.len() > limit(kind) {
        return None;
    }
    let mut meta = Meta {
        id,
        base,
        kind,
        raw: raw.len() as u32,
        size: 0,
        crc: crc32fast::hash(&raw),
    };
    let bytes = if raw.len() >= 4096 {
        let mut compressed = Vec::with_capacity(WIRE.min(raw.len() * 95 / 100));
        if zstd::bulk::Compressor::new(1)
            .and_then(|mut codec| codec.compress_to_buffer(&raw, &mut compressed))
            .is_ok()
        {
            compressed.shrink_to_fit();
            compressed
        } else {
            raw
        }
    } else {
        raw
    };
    meta.size = bytes.len() as u32;
    allowed(meta, true).then_some((meta, bytes))
}

struct BoundedWriter {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for BoundedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct StreamPacker {
    raw_len: usize,
    crc: crc32fast::Hasher,
    hash: blake3::Hasher,
    raw_backup: Option<Vec<u8>>,
    encoder: Option<zstd::stream::write::Encoder<'static, BoundedWriter>>,
    max_raw: usize,
    max_wire: usize,
}

impl StreamPacker {
    fn new(max_raw: usize, max_wire: usize) -> Option<Self> {
        let writer = BoundedWriter {
            bytes: Vec::new(),
            limit: max_wire,
        };
        let encoder = zstd::stream::write::Encoder::new(writer, 1).ok()?;
        Some(Self {
            raw_len: 0,
            crc: crc32fast::Hasher::new(),
            hash: blake3::Hasher::new(),
            raw_backup: Some(Vec::new()),
            encoder: Some(encoder),
            max_raw,
            max_wire,
        })
    }

    fn feed(&mut self, chunk: &[u8]) -> Option<()> {
        let next = self.raw_len.checked_add(chunk.len())?;
        if next > self.max_raw {
            return None;
        }
        self.raw_len = next;
        self.crc.update(chunk);
        self.hash.update(chunk);
        if let Some(backup) = &mut self.raw_backup {
            if next <= self.max_wire {
                backup.extend_from_slice(chunk);
            } else {
                self.raw_backup = None;
            }
        }
        if let Some(encoder) = &mut self.encoder {
            if encoder.write_all(chunk).is_err() {
                self.encoder = None;
                self.raw_backup.as_ref()?;
            }
        }
        Some(())
    }

    fn finish(self, kind: Kind, id: u64, base: u64) -> Option<(Meta, Vec<u8>, blake3::Hash)> {
        if self.raw_len == 0 {
            return None;
        }
        let crc = self.crc.finalize();
        let hash = self.hash.finalize();
        let bytes = if self.raw_len >= 4096 {
            let compressed = self
                .encoder
                .and_then(|encoder| encoder.finish().ok())
                .map(|writer| writer.bytes)
                .filter(|bytes| bytes.len() <= self.raw_len * 95 / 100);
            if let Some(mut compressed) = compressed {
                compressed.shrink_to_fit();
                compressed
            } else {
                self.raw_backup?
            }
        } else {
            self.raw_backup?
        };
        let meta = Meta {
            id,
            base,
            kind,
            raw: self.raw_len as u32,
            size: bytes.len() as u32,
            crc,
        };
        allowed(meta, true).then_some((meta, bytes, hash))
    }
}

pub(super) fn pack_files(
    paths: Vec<PathBuf>,
    valid: &impl Fn() -> bool,
) -> Option<(Meta, Vec<u8>, blake3::Hash)> {
    if !(1..=FILE_COUNT).contains(&paths.len()) || !valid() {
        return None;
    }
    let mut packer = StreamPacker::new(limit(Kind::Files), WIRE)?;
    let mut seen_names = HashSet::new();
    let mut buf = vec![0u8; IO_CHUNK];
    for path in paths {
        if !valid() {
            return None;
        }
        let name = path.file_name()?.to_str()?;
        if !safe_name(name) || !seen_names.insert(name.to_lowercase()) {
            return None;
        }
        let (mut file, _parents) = open_local_file(&path)?;
        let info = file.metadata().ok()?;
        let size = usize::try_from(info.len()).ok()?;
        if !info.is_file()
            || size > limit(Kind::Files)
            || packer
                .raw_len
                .checked_add(6)?
                .checked_add(name.len())?
                .checked_add(size)?
                > limit(Kind::Files)
        {
            return None;
        }
        packer.feed(&(name.len() as u16).to_le_bytes())?;
        packer.feed(&(size as u32).to_le_bytes())?;
        packer.feed(name.as_bytes())?;
        let mut remaining = size;
        while remaining > 0 {
            if !valid() {
                return None;
            }
            let want = remaining.min(buf.len());
            let read = file.read(&mut buf[..want]).ok()?;
            if read == 0 {
                return None;
            }
            packer.feed(&buf[..read])?;
            remaining -= read;
        }
        if file.read(&mut [0]).ok()? != 0 {
            return None;
        }
    }
    valid().then(|| packer.finish(Kind::Files, 1, 0)).flatten()
}

pub(super) fn unpack(meta: Meta, bytes: Vec<u8>, files: bool) -> Option<Vec<u8>> {
    if !allowed(meta, files) || bytes.len() != meta.size as usize {
        return None;
    }
    let raw = if meta.size < meta.raw {
        zstd::bulk::decompress(&bytes, meta.raw as usize).ok()?
    } else {
        bytes
    };
    (raw.len() == meta.raw as usize && crc32fast::hash(&raw) == meta.crc).then_some(raw)
}

fn read_exact_bounded<R: Read>(
    reader: &mut R,
    dst: &mut [u8],
    raw_len: &mut usize,
    raw_limit: usize,
    crc: &mut crc32fast::Hasher,
    hash: &mut blake3::Hasher,
) -> Option<()> {
    let mut filled = 0;
    while filled < dst.len() {
        let n = reader.read(&mut dst[filled..]).ok()?;
        if n == 0 {
            return None;
        }
        *raw_len = raw_len.checked_add(n)?;
        if *raw_len > raw_limit {
            return None;
        }
        crc.update(&dst[filled..filled + n]);
        hash.update(&dst[filled..filled + n]);
        filled += n;
    }
    Some(())
}

pub(super) fn unpack_and_stage(
    meta: Meta,
    bytes: Vec<u8>,
    files_enabled: bool,
    valid: &impl Fn() -> bool,
) -> Option<(tempfile::TempDir, Vec<String>, blake3::Hash)> {
    if meta.kind != Kind::Files
        || !allowed(meta, files_enabled)
        || bytes.len() != meta.size as usize
        || !valid()
    {
        return None;
    }
    let raw_limit = meta.raw as usize;
    if meta.size < meta.raw {
        let mut decoder = zstd::stream::read::Decoder::new(&bytes[..]).ok()?;
        stage_reader(&mut decoder, raw_limit, meta.crc, valid)
    } else {
        let mut cursor = &bytes[..];
        stage_reader(&mut cursor, raw_limit, meta.crc, valid)
    }
}

fn stage_reader<R: Read>(
    reader: &mut R,
    raw_limit: usize,
    expected_crc: u32,
    valid: &impl Fn() -> bool,
) -> Option<(tempfile::TempDir, Vec<String>, blake3::Hash)> {
    let dir = tempfile::Builder::new()
        .prefix("remote-ward-")
        .tempdir()
        .ok()?;
    let mut files = Vec::new();
    let mut seen_names = HashSet::new();
    let mut raw_len = 0usize;
    let mut crc = crc32fast::Hasher::new();
    let mut hash = blake3::Hasher::new();
    let mut buf = vec![0u8; IO_CHUNK];
    while raw_len < raw_limit {
        if !valid() || files.len() >= FILE_COUNT {
            return None;
        }
        let mut header = [0u8; 6];
        read_exact_bounded(
            reader,
            &mut header,
            &mut raw_len,
            raw_limit,
            &mut crc,
            &mut hash,
        )?;
        let len = u16::from_le_bytes([header[0], header[1]]) as usize;
        let size = u32::from_le_bytes([header[2], header[3], header[4], header[5]]) as usize;
        if len == 0 || len > 1020 || len > raw_limit - raw_len || size > raw_limit - raw_len {
            return None;
        }
        let mut name_bytes = vec![0u8; len];
        read_exact_bounded(
            reader,
            &mut name_bytes,
            &mut raw_len,
            raw_limit,
            &mut crc,
            &mut hash,
        )?;
        let name = std::str::from_utf8(&name_bytes).ok()?;
        if !safe_name(name) || !seen_names.insert(name.to_lowercase()) {
            return None;
        }
        let path = dir.path().join(name);
        let mut file = File::create_new(&path).ok()?;
        let mut remaining = size;
        while remaining > 0 {
            if !valid() {
                return None;
            }
            let want = remaining.min(buf.len());
            read_exact_bounded(
                reader,
                &mut buf[..want],
                &mut raw_len,
                raw_limit,
                &mut crc,
                &mut hash,
            )?;
            file.write_all(&buf[..want]).ok()?;
            remaining -= want;
        }
        files.push(path.to_str()?.to_owned());
    }
    let mut extra = [0u8; 1];
    if reader.read(&mut extra).ok()? != 0 {
        return None;
    }
    (raw_len == raw_limit && crc.finalize() == expected_crc && !files.is_empty() && valid())
        .then_some((dir, files, hash.finalize()))
}

fn dib_len(data: &[u8], kind: Kind) -> Option<usize> {
    let dword = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
    if data.len() < 40 {
        return None;
    }
    let header = dword(0) as usize;
    if !matches!(header, 40 | 108 | 124)
        || data.len() < header
        || (kind == Kind::DibV5 && header != 124)
    {
        return None;
    }
    let width = dword(4) as usize;
    let height = (dword(8) as i32).unsigned_abs() as usize;
    let depth = u16::from_le_bytes([data[14], data[15]]) as usize;
    let format = dword(16);
    let clr_used = dword(32) as usize;
    if !(1..=32768).contains(&width)
        || !(1..=32768).contains(&height)
        || data[12..14] != [1, 0]
        || !matches!(depth, 24 | 32)
        || !(format == 0 || format == 3 && depth == 32)
        || clr_used > 256
        || (header >= 108 && matches!(dword(56), 0x4c494e4b | 0x4d424544))
        || (header == 124 && (dword(112) != 0 || dword(116) != 0))
    {
        return None;
    }
    let pixels = width
        .checked_mul(depth)?
        .div_ceil(32)
        .checked_mul(4)?
        .checked_mul(height)?;
    if dword(20) != 0 && dword(20) as usize != pixels {
        return None;
    }
    let masks = if header == 40 && format == 3 { 12 } else { 0 };
    let palette = clr_used.checked_mul(4)?;
    let size = header
        .checked_add(masks)?
        .checked_add(palette)?
        .checked_add(pixels)?;
    (size <= data.len()).then_some(size)
}

pub(crate) fn safe_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    !name.is_empty()
        && name.encode_utf16().count() <= 255
        && !name.ends_with(['.', ' '])
        && !name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
        && !name.chars().any(|c| {
            c.is_control()
                || matches!(
                    c,
                    '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        })
        && !matches!(
            stem.as_str(),
            "CON" | "PRN" | "NUL" | "AUX" | "CONIN$" | "CONOUT$"
        )
        && !["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix)
                .is_some_and(|tail| tail.chars().count() == 1 && "0123456789¹²³".contains(tail))
        })
}

fn drive_type_allowed(drive: u32) -> bool {
    matches!(drive, 2 | 3 | 6)
}

fn file_attrs_allowed(attrs: u32) -> bool {
    attrs & DISALLOWED_FILE_ATTRS == 0
}

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn open_directory_handle(path: &Path) -> Option<File> {
    let dir = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(3)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .ok()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: dir owns a live handle and info is writable for the call.
    unsafe { GetFileInformationByHandle(HANDLE(dir.as_raw_handle()), &mut info) }.ok()?;
    (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0
        && info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
        .then_some(dir)
}

fn open_local_file(path: &Path) -> Option<(File, Vec<File>)> {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    if !path.is_absolute() || !matches!(prefix.kind(), Prefix::Disk(_)) {
        return None;
    }
    let parent = path.parent()?;
    let ancestors: Vec<_> = parent.ancestors().collect();
    let root = ancestors.last()?;
    let root_wide = wide_path(root);
    // SAFETY: root_wide is NUL-terminated and lives throughout the call.
    let drive = unsafe { GetDriveTypeW(PCWSTR(root_wide.as_ptr())) };
    if !drive_type_allowed(drive) {
        return None;
    }
    let mut parents = Vec::with_capacity(ancestors.len());
    for ancestor in ancestors.into_iter().rev() {
        parents.push(open_directory_handle(ancestor)?);
    }
    let file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .ok()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns a live handle and info is writable for the call.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.ok()?;
    if !file_attrs_allowed(info.dwFileAttributes) {
        return None;
    }
    Some((file, parents))
}

#[cfg(test)]
fn collect(paths: Vec<PathBuf>) -> Option<Vec<u8>> {
    if !(1..=FILE_COUNT).contains(&paths.len()) {
        return None;
    }
    let mut bytes = Vec::new();
    let mut seen_names = HashSet::new();
    for path in paths {
        let name = path.file_name()?.to_str()?;
        if !safe_name(name) || !seen_names.insert(name.to_lowercase()) {
            return None;
        }
        let (mut file, _parents) = open_local_file(&path)?;
        let info = file.metadata().ok()?;
        let size = usize::try_from(info.len()).ok()?;
        if !info.is_file()
            || size > limit(Kind::Files)
            || bytes.len() + 6 + name.len() + size > limit(Kind::Files)
        {
            return None;
        }
        bytes.extend((name.len() as u16).to_le_bytes());
        bytes.extend((size as u32).to_le_bytes());
        bytes.extend_from_slice(name.as_bytes());
        let offset = bytes.len();
        bytes.resize(offset + size, 0);
        file.read_exact(&mut bytes[offset..]).ok()?;
        if file.read(&mut [0]).ok()? != 0 {
            return None;
        }
    }
    Some(bytes)
}

#[cfg(test)]
fn stage(bytes: &[u8]) -> Option<(tempfile::TempDir, Vec<String>)> {
    let mut cursor = bytes;
    let crc = crc32fast::hash(bytes);
    stage_reader(&mut cursor, bytes.len(), crc, &|| true).map(|(dir, files, _)| (dir, files))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Marker([u8; 16]);

impl Marker {
    fn format() -> Option<u32> {
        static FORMAT: std::sync::OnceLock<Option<NonZeroU32>> = std::sync::OnceLock::new();
        FORMAT
            .get_or_init(|| raw::register_format("RemoteWard.ClipboardOrigin.v1"))
            .map(NonZeroU32::get)
    }

    fn write() -> Option<Self> {
        let mut bytes = [0; 16];
        getrandom::getrandom(&mut bytes).ok()?;
        raw::set_without_clear(Self::format()?, &bytes).ok()?;
        Some(Self(bytes))
    }

    fn matches(self) -> bool {
        let mut bytes = [0; 16];
        Self::format().is_some_and(|format| {
            is_format_avail(format)
                && raw::get(format, &mut bytes) == Ok(bytes.len())
                && bytes == self.0
        })
    }
}

#[cfg(test)]
pub(super) enum Snapshot {
    Own,
    Copy(Kind, Vec<u8>),
}

struct PrivacyFormats {
    exclude: u32,
    ignore: u32,
    history: u32,
    cloud: u32,
}

impl PrivacyFormats {
    fn registered() -> Option<&'static Self> {
        static FORMATS: std::sync::OnceLock<Option<PrivacyFormats>> = std::sync::OnceLock::new();
        FORMATS
            .get_or_init(|| {
                Some(Self {
                    exclude: raw::register_format("ExcludeClipboardContentFromMonitorProcessing")?
                        .get(),
                    ignore: raw::register_format("Clipboard Viewer Ignore")?.get(),
                    history: raw::register_format("CanIncludeInClipboardHistory")?.get(),
                    cloud: raw::register_format("CanUploadToCloudClipboard")?.get(),
                })
            })
            .as_ref()
    }

    fn permits_copy(
        &self,
        available: impl Fn(u32) -> bool,
        flag: impl Fn(u32) -> Option<u32>,
    ) -> bool {
        !available(self.exclude)
            && !available(self.ignore)
            && [self.history, self.cloud]
                .into_iter()
                .all(|id| !available(id) || flag(id) == Some(1))
    }
}

pub(super) enum ReadOutcome {
    Busy,
    Own,
    Unsupported,
    Files(Vec<PathBuf>),
    Bytes(Kind, Vec<u8>),
}

pub(super) enum StagedPayload {
    Files(tempfile::TempDir, Vec<String>),
    Bytes(Kind, Vec<u8>),
}

pub(super) fn snapshot_item(
    expected: NonZeroU32,
    files: bool,
    marker: Option<Marker>,
) -> Option<ReadOutcome> {
    let formats = PrivacyFormats::registered();
    let Ok(guard) = Clipboard::new_attempts(5) else {
        return Some(ReadOutcome::Busy);
    };
    if seq_num() != Some(expected) {
        return None;
    }
    if marker.is_some_and(Marker::matches) {
        return Some(ReadOutcome::Own);
    }
    if !formats.is_some_and(|formats| {
        formats.permits_copy(is_format_avail, |id| {
            let mut value = [0; 4];
            (raw::get(id, &mut value).ok()? == value.len()).then(|| u32::from_le_bytes(value))
        })
    }) {
        return Some(ReadOutcome::Unsupported);
    }
    Some(read_item(guard, files))
}

fn read_item(guard: Clipboard, files: bool) -> ReadOutcome {
    let bounded = |fmt, max| clipboard_win::size(fmt).is_some_and(|n| n.get() <= max);
    if is_format_avail(CF_HDROP) {
        if !files || !bounded(CF_HDROP, MIB) {
            return ReadOutcome::Unsupported;
        }
        let Ok(paths) = clipboard_win::get::<Vec<PathBuf>, _>(FileList) else {
            return ReadOutcome::Unsupported;
        };
        drop(guard);
        return ReadOutcome::Files(paths);
    }
    for (fmt, kind) in [(CF_DIBV5, Kind::DibV5), (CF_DIB, Kind::Dib)] {
        if is_format_avail(fmt) && bounded(fmt, limit(kind)) {
            if let Ok(mut data) = clipboard_win::get::<Vec<u8>, _>(RawData(fmt)) {
                if let Some(size) = dib_len(&data, kind) {
                    data.truncate(size);
                    return ReadOutcome::Bytes(kind, data);
                }
            }
        }
    }
    if is_format_avail(CF_UNICODETEXT) && bounded(CF_UNICODETEXT, 2 * MIB + 16) {
        if let Ok(text) = clipboard_win::get::<String, _>(Unicode) {
            return ReadOutcome::Bytes(Kind::Text, text.into_bytes());
        }
    }
    ReadOutcome::Unsupported
}

pub(super) fn publish_prepared(
    payload: StagedPayload,
    expected: Option<NonZeroU32>,
    valid: impl Fn() -> bool,
) -> Option<(NonZeroU32, Option<Marker>)> {
    if !valid() {
        return None;
    }
    let guard = Clipboard::new_attempts(10).ok()?;
    if !valid() || seq_num() != expected {
        return None;
    }
    let staged_dir = match payload {
        StagedPayload::Bytes(Kind::Text, raw) => {
            let text = std::str::from_utf8(&raw).ok()?;
            if text.contains('\0') {
                return None;
            }
            clipboard_win::set(Unicode, text).ok()?;
            None
        }
        StagedPayload::Bytes(kind @ (Kind::Dib | Kind::DibV5), raw) => {
            if dib_len(&raw, kind)? != raw.len() {
                return None;
            }
            raw::set(
                if kind == Kind::DibV5 {
                    CF_DIBV5
                } else {
                    CF_DIB
                },
                &raw,
            )
            .ok()?;
            None
        }
        StagedPayload::Bytes(Kind::Files, _) => return None,
        StagedPayload::Files(dir, paths) => {
            raw::set_file_list_with(&paths, clipboard_win::options::DoClear).ok()?;
            Some(dir)
        }
    };
    let marker = Marker::write();
    let seq = seq_num()?;
    drop(guard);
    if let Some(dir) = staged_dir {
        keep_until_replaced(dir, seq);
    }
    Some((seq, marker))
}

struct StagedFiles {
    id: u64,
    dir: tempfile::TempDir,
    seq: NonZeroU32,
}

fn keep_until_replaced(dir: tempfile::TempDir, seq: NonZeroU32) {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    static ACTIVE: parking_lot::Mutex<Option<StagedFiles>> = parking_lot::Mutex::new(None);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut current = ACTIVE.lock();
    let running = current.is_some();
    *current = Some(StagedFiles { id, dir, seq });
    drop(current);
    if !running {
        let spawned = std::thread::Builder::new()
            .name("clipboard-cleanup".into())
            .spawn(|| loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                let (id, dir_path, seq) = {
                    let active = ACTIVE.lock();
                    let Some(files) = active.as_ref() else {
                        break;
                    };
                    (files.id, files.dir.path().to_owned(), files.seq)
                };
                if seq_num() == Some(seq) {
                    continue;
                }
                let Ok(guard) = Clipboard::new() else {
                    continue;
                };
                let still_ours = is_format_avail(CF_HDROP)
                    && clipboard_win::size(CF_HDROP).is_some_and(|n| n.get() <= MIB)
                    && clipboard_win::get::<Vec<PathBuf>, _>(FileList)
                        .is_ok_and(|paths| paths.iter().any(|path| path.starts_with(&dir_path)));
                let refreshed_seq = still_ours.then(seq_num).flatten();
                drop(guard);
                let mut active = ACTIVE.lock();
                let Some(files) = active.as_mut() else {
                    break;
                };
                if files.id != id {
                    continue;
                }
                if let Some(new_seq) = refreshed_seq {
                    files.seq = new_seq;
                } else if !still_ours {
                    active.take();
                    break;
                }
            });
        if let Err(err) = spawned {
            tracing::warn!(error = %err, "Failed to start clipboard cleanup thread");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lossless_compression_checks_size_integrity_and_consent() {
        let text = "строка ".repeat(12000).into_bytes();
        let (meta, bytes) = pack(Kind::Text, text.clone(), 3, 2).unwrap();
        assert!(bytes.len() < text.len() / 2);
        assert_eq!(unpack(meta, bytes.clone(), false).unwrap(), text);
        for bad in [
            Meta { crc: 0, ..meta },
            Meta {
                raw: meta.raw - 1,
                ..meta
            },
            Meta {
                raw: u32::MAX,
                ..meta
            },
            Meta {
                size: u32::MAX,
                ..meta
            },
            Meta {
                kind: Kind::Files,
                ..meta
            },
        ] {
            assert!(unpack(bad, bytes.clone(), false).is_none());
        }
        let tiny = "ёж".as_bytes().to_vec();
        assert_eq!(pack(Kind::Text, tiny.clone(), 2, 0).unwrap().1, tiny);
        let mut noise = vec![0; 65536];
        getrandom::getrandom(&mut noise).unwrap();
        assert_eq!(pack(Kind::Files, noise.clone(), 2, 0).unwrap().1, noise);
        assert!(pack(Kind::Text, vec![1; MIB + 1], 2, 0).is_none());
        assert!(!allowed(
            Meta {
                kind: Kind::Files,
                raw: 100 * MIB as u32,
                size: WIRE as u32 + 1,
                ..meta
            },
            true
        ));
    }
    #[test]
    fn native_dib_roundtrip_and_bounds() {
        for (kind, header) in [(Kind::Dib, 40u32), (Kind::DibV5, 124)] {
            let mut data = vec![0; header as usize + 80 * 60 * 4];
            data[..4].copy_from_slice(&header.to_le_bytes());
            data[4..8].copy_from_slice(&80i32.to_le_bytes());
            data[8..12].copy_from_slice(&(-60i32).to_le_bytes());
            data[12..16].copy_from_slice(&[1, 0, 32, 0]);
            assert_eq!(dib_len(&data, kind), Some(data.len()));
            let (meta, bytes) = pack(kind, data.clone(), 1, 0).unwrap();
            assert_eq!(unpack(meta, bytes, false).unwrap(), data);
            data.pop();
            assert!(dib_len(&data, kind).is_none());
            data[4..8].fill(255);
            assert!(dib_len(&data, kind).is_none());
        }
    }

    #[test]
    fn clipboard_privacy_markers_and_dword_flags_are_checked_before_copy() {
        let formats = PrivacyFormats {
            exclude: 1,
            ignore: 2,
            history: 3,
            cloud: 4,
        };
        assert!(formats.permits_copy(|_| false, |_| panic!()));
        for marker in [formats.exclude, formats.ignore] {
            assert!(!formats.permits_copy(|id| id == marker, |_| panic!()));
        }
        for flag in [formats.history, formats.cloud] {
            for value in [None, Some(0), Some(2)] {
                assert!(!formats.permits_copy(|id| id == flag, |_| value));
            }
        }
        assert!(formats.permits_copy(|id| id >= 3, |_| Some(1)));
        assert!(!formats.permits_copy(|id| id >= 3, |id| Some(u32::from(id == 3))));
    }

    #[test]
    fn long_filename_survives_collection_and_staging() {
        let name = format!("{}.txt", "ф".repeat(226));
        let src = tempfile::tempdir().unwrap();
        let path = src.path().join(&name);
        std::fs::write(&path, b"example").unwrap();
        let data = collect(vec![path]).unwrap();
        let (_dir, files) = stage(&data).unwrap();
        assert_eq!(Path::new(&files[0]).file_name().unwrap(), name.as_str());
        assert_eq!(std::fs::read(&files[0]).unwrap(), b"example");
    }

    #[test]
    fn isolated_files_roundtrip_and_reject_bad_names() {
        for name in [
            "..", r"..\file", "a:b", "CON.txt", "nul", "COM1.bat", "test.", "b/ab", "LPT²", "a\0b",
        ] {
            assert!(!safe_name(name));
        }
        let src = tempfile::tempdir().unwrap();
        let path = src.path().join("большой.txt");
        std::fs::write(&path, vec![42u8; WIRE + 1]).unwrap();
        let data = collect(vec![path.clone()]).unwrap();
        let (meta, wire) = pack(Kind::Files, data, 1, 0).unwrap();
        assert!(meta.size < WIRE as u32 && meta.raw > WIRE as u32);
        let bytes = unpack(meta, wire, true).unwrap();
        assert!(stage(&bytes[..bytes.len() - 1]).is_none());
        let (dir, files) = stage(&bytes).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(Path::new(&files[0]).parent(), Some(dir.path()));
        assert_eq!(
            std::fs::read(&files[0]).unwrap(),
            std::fs::read(&path).unwrap()
        );
        assert!(collect(vec![src.path().to_owned()]).is_none());
    }

    #[test]
    fn dib_with_optional_palette_validates_bounds() {
        for (kind, header, format, depth) in [
            (Kind::Dib, 40u32, 0u32, 24u16),
            (Kind::Dib, 40, 0, 32),
            (Kind::Dib, 40, 3, 32),
            (Kind::DibV5, 124, 0, 32),
            (Kind::DibV5, 124, 3, 32),
        ] {
            let masks = if header == 40 && format == 3 { 12 } else { 0 };
            let pixels = (8usize * usize::from(depth)).div_ceil(32) * 4 * 4;
            for clr_used in [0u32, 16, 256] {
                let palette = clr_used as usize * 4;
                let total = header as usize + masks + palette + pixels;
                let mut data = vec![0u8; total];
                data[..4].copy_from_slice(&header.to_le_bytes());
                data[4..8].copy_from_slice(&8i32.to_le_bytes());
                data[8..12].copy_from_slice(&(-4i32).to_le_bytes());
                data[12..14].copy_from_slice(&1u16.to_le_bytes());
                data[14..16].copy_from_slice(&depth.to_le_bytes());
                data[16..20].copy_from_slice(&format.to_le_bytes());
                data[20..24].copy_from_slice(&(pixels as u32).to_le_bytes());
                data[32..36].copy_from_slice(&clr_used.to_le_bytes());
                assert_eq!(dib_len(&data, kind), Some(total));
                let mut truncated = data.clone();
                truncated.pop();
                assert!(dib_len(&truncated, kind).is_none());
                data[32..36].copy_from_slice(&257u32.to_le_bytes());
                assert!(dib_len(&data, kind).is_none());
                data[32..36].copy_from_slice(&u32::MAX.to_le_bytes());
                assert!(dib_len(&data, kind).is_none());
            }
        }
    }

    #[test]
    fn duplicate_names_bidi_marks_and_remote_drives_are_rejected() {
        for name in [
            "a\u{200e}b.txt",
            "a\u{200f}b.txt",
            "a\u{061c}b.txt",
            "a\u{202e}txt.exe",
            "a\u{2066}b.txt",
        ] {
            assert!(!safe_name(name));
        }
        assert!(drive_type_allowed(2));
        assert!(drive_type_allowed(3));
        assert!(drive_type_allowed(6));
        assert!(!drive_type_allowed(0));
        assert!(!drive_type_allowed(1));
        assert!(!drive_type_allowed(4));
        assert!(!drive_type_allowed(5));
        assert!(!file_attrs_allowed(FILE_ATTRIBUTE_OFFLINE.0));
        assert!(!file_attrs_allowed(FILE_ATTRIBUTE_REPARSE_POINT.0));
        assert!(!file_attrs_allowed(FILE_ATTRIBUTE_RECALL_ON_OPEN.0));
        assert!(!file_attrs_allowed(FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0));
        assert!(file_attrs_allowed(FILE_ATTRIBUTE_ARCHIVE.0));

        let d1 = tempfile::tempdir().unwrap();
        let d2 = tempfile::tempdir().unwrap();
        let f1 = d1.path().join("Report.txt");
        let f2 = d2.path().join("report.txt");
        std::fs::write(&f1, b"one").unwrap();
        std::fs::write(&f2, b"two").unwrap();
        assert!(collect(vec![f1.clone(), f2.clone()]).is_none());
        assert!(pack_files(vec![f1, f2], &|| true).is_none());

        let mut dup_blob = Vec::new();
        for name in ["dup.txt", "DUP.TXT"] {
            dup_blob.extend((name.len() as u16).to_le_bytes());
            dup_blob.extend(1u32.to_le_bytes());
            dup_blob.extend_from_slice(name.as_bytes());
            dup_blob.push(b'x');
        }
        assert!(stage(&dup_blob).is_none());
    }

    #[test]
    fn streaming_file_pack_and_stage_roundtrip_and_cancel() {
        let src = tempfile::tempdir().unwrap();
        let large = src.path().join("large.bin");
        let small = src.path().join("small.txt");
        std::fs::write(&large, vec![7u8; WIRE + 1024]).unwrap();
        std::fs::write(&small, b"hello").unwrap();
        let (meta, wire, hash) = pack_files(vec![large.clone(), small.clone()], &|| true).unwrap();
        assert!(meta.size < 16 * 1024);
        assert!(wire.capacity() <= 16 * 1024);
        assert!(meta.raw as usize > WIRE);
        let raw_ref = unpack(meta, wire.clone(), true).unwrap();
        assert_eq!(blake3::hash(&raw_ref), hash);

        let (dir, files, staged_hash) =
            unpack_and_stage(meta, wire.clone(), true, &|| true).unwrap();
        assert_eq!(staged_hash, hash);
        assert_eq!(files.len(), 2);
        assert_eq!(Path::new(&files[0]).parent(), Some(dir.path()));
        assert_eq!(
            std::fs::read(&files[0]).unwrap(),
            std::fs::read(&large).unwrap()
        );
        assert_eq!(std::fs::read(&files[1]).unwrap(), b"hello");

        assert!(pack_files(vec![large.clone()], &|| false).is_none());
        assert!(unpack_and_stage(meta, wire.clone(), true, &|| false).is_none());
        assert!(unpack_and_stage(meta, wire, false, &|| true).is_none());

        let incompressible = src.path().join("noise.bin");
        let mut noise = vec![0u8; WIRE + 4096];
        getrandom::getrandom(&mut noise).unwrap();
        std::fs::write(&incompressible, &noise).unwrap();
        assert!(pack_files(vec![incompressible], &|| true).is_none());

        let tiny = src.path().join("tiny.txt");
        std::fs::write(&tiny, b"abc").unwrap();
        let (meta, wire, tiny_hash) = pack_files(vec![tiny], &|| true).unwrap();
        assert_eq!(meta.size, meta.raw);
        let (dir, files, staged_hash) = unpack_and_stage(meta, wire, true, &|| true).unwrap();
        assert_eq!(staged_hash, tiny_hash);
        assert_eq!(std::fs::read(&files[0]).unwrap(), b"abc");
        assert!(Path::new(&files[0]).starts_with(dir.path()));
    }
}
