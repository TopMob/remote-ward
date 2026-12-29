use super::{Kind, Meta};
use clipboard_win::{formats::*, is_format_avail, raw, seq_num, Clipboard};
use std::io::{Read, Write};
use std::num::NonZeroU32;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf, Prefix};

const MIB: usize = 1024 * 1024;
const WIRE: usize = 20 * MIB;
const FILE_COUNT: usize = 64;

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
    if !(1..=32768).contains(&width)
        || !(1..=32768).contains(&height)
        || data[12..14] != [1, 0]
        || !matches!(depth, 24 | 32)
        || !(format == 0 || format == 3 && depth == 32)
        || dword(32) != 0
        || (header >= 108 && matches!(dword(56), 0x4c494e4b | 0x4d424544))
        || (header == 124 && (dword(112) != 0 || dword(116) != 0))
    {
        return None;
    }
    let pixels = (width * depth).div_ceil(32) * 4 * height;
    if dword(20) != 0 && dword(20) as usize != pixels {
        return None;
    }
    let size = header + if header == 40 && format == 3 { 12 } else { 0 } + pixels;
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
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        && !matches!(
            stem.as_str(),
            "CON" | "PRN" | "NUL" | "AUX" | "CONIN$" | "CONOUT$"
        )
        && !["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix)
                .is_some_and(|tail| tail.chars().count() == 1 && "0123456789¹²³".contains(tail))
        })
}

fn local_file(path: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    path.is_absolute()
        && matches!(prefix.kind(), Prefix::Disk(_))
        && path.ancestors().all(|p| {
            p.symlink_metadata()
                .is_ok_and(|m| m.file_attributes() & 0x400 == 0)
        })
}

fn collect(paths: Vec<PathBuf>) -> Option<Vec<u8>> {
    if !(1..=FILE_COUNT).contains(&paths.len()) {
        return None;
    }
    let mut bytes = Vec::new();
    for path in paths {
        let name = path.file_name()?.to_str()?;
        if !safe_name(name) || !local_file(&path) {
            return None;
        }
        let mut file = std::fs::File::open(&path).ok()?;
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

fn stage(mut bytes: &[u8]) -> Option<(tempfile::TempDir, Vec<String>)> {
    let dir = tempfile::Builder::new()
        .prefix("remote-ward-")
        .tempdir()
        .ok()?;
    let mut files = Vec::new();
    while !bytes.is_empty() {
        if files.len() >= FILE_COUNT {
            return None;
        }
        let header = bytes.split_off(..6)?;
        let len = u16::from_le_bytes(header[..2].try_into().ok()?) as usize;
        let size = u32::from_le_bytes(header[2..].try_into().ok()?) as usize;
        let name = std::str::from_utf8(bytes.split_off(..len)?).ok()?;
        if !safe_name(name) {
            return None;
        }
        let path = dir.path().join(name);
        let mut file = std::fs::File::create_new(&path).ok()?;
        file.write_all(bytes.split_off(..size)?).ok()?;
        files.push(path.to_str()?.to_owned());
    }
    (!files.is_empty()).then_some((dir, files))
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

pub(super) enum Snapshot {
    Own,
    Copy(Kind, Vec<u8>),
    Unsupported,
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

pub(super) fn snapshot(
    expected: NonZeroU32,
    files: bool,
    marker: Option<Marker>,
) -> Option<Snapshot> {
    let formats = PrivacyFormats::registered();
    let guard = Clipboard::new_attempts(5).ok()?;
    if seq_num() != Some(expected) {
        return None;
    }
    if marker.is_some_and(Marker::matches) {
        return Some(Snapshot::Own);
    }
    if !formats.is_some_and(|formats| {
        formats.permits_copy(is_format_avail, |id| {
            let mut value = [0; 4];
            (raw::get(id, &mut value).ok()? == value.len()).then(|| u32::from_le_bytes(value))
        })
    }) {
        return Some(Snapshot::Unsupported);
    }
    Some(match read(guard, files) {
        Some((kind, bytes)) => Snapshot::Copy(kind, bytes),
        None => Snapshot::Unsupported,
    })
}

fn read(guard: Clipboard, files: bool) -> Option<(Kind, Vec<u8>)> {
    let bounded = |fmt, max| clipboard_win::size(fmt).is_some_and(|n| n.get() <= max);
    if is_format_avail(CF_HDROP) {
        if !files || !bounded(CF_HDROP, MIB) {
            return None;
        }
        let paths = clipboard_win::get::<Vec<PathBuf>, _>(FileList).ok()?;
        drop(guard);
        return Some((Kind::Files, collect(paths)?));
    }
    for (fmt, kind) in [(CF_DIBV5, Kind::DibV5), (CF_DIB, Kind::Dib)] {
        if is_format_avail(fmt) && bounded(fmt, limit(kind)) {
            if let Ok(mut data) = clipboard_win::get::<Vec<u8>, _>(RawData(fmt)) {
                if let Some(size) = dib_len(&data, kind) {
                    data.truncate(size);
                    return Some((kind, data));
                }
            }
        }
    }
    if is_format_avail(CF_UNICODETEXT) && bounded(CF_UNICODETEXT, 2 * MIB + 16) {
        let text = clipboard_win::get::<String, _>(Unicode).ok()?;
        return Some((Kind::Text, text.into_bytes()));
    }
    None
}

pub(super) fn publish(
    kind: Kind,
    raw: &[u8],
    expected: Option<NonZeroU32>,
    valid: impl Fn() -> bool,
) -> Option<(NonZeroU32, Option<Marker>)> {
    if !valid() {
        return None;
    }
    let staged = if kind == Kind::Files {
        Some(stage(raw)?)
    } else {
        None
    };
    let guard = Clipboard::new_attempts(10).ok()?;
    if !valid() || seq_num() != expected {
        return None;
    }
    match kind {
        Kind::Text => {
            let text = std::str::from_utf8(raw).ok()?;
            if text.contains('\0') {
                return None;
            }
            clipboard_win::set(Unicode, text).ok()?;
        }
        Kind::Dib | Kind::DibV5 => {
            if dib_len(raw, kind)? != raw.len() {
                return None;
            }
            raw::set(
                if kind == Kind::DibV5 {
                    CF_DIBV5
                } else {
                    CF_DIB
                },
                raw,
            )
            .ok()?;
        }
        Kind::Files => {
            raw::set_file_list_with(&staged.as_ref()?.1, clipboard_win::options::DoClear).ok()?;
        }
    }
    let marker = Marker::write();
    let seq = seq_num()?;
    drop(guard);
    if let Some((dir, _)) = staged {
        keep_until_replaced(dir, seq);
    }
    Some((seq, marker))
}

struct StagedFiles {
    dir: tempfile::TempDir,
    seq: NonZeroU32,
}

fn keep_until_replaced(dir: tempfile::TempDir, seq: NonZeroU32) {
    static ACTIVE: parking_lot::Mutex<Option<StagedFiles>> = parking_lot::Mutex::new(None);
    let mut current = ACTIVE.lock();
    let running = current.is_some();
    *current = Some(StagedFiles { dir, seq });
    if !running {
        let _ = std::thread::Builder::new()
            .name("clipboard-cleanup".into())
            .spawn(|| loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                let mut active = ACTIVE.lock();
                let Some(files) = active.as_mut() else { break };
                if seq_num() == Some(files.seq) {
                    continue;
                }
                let Ok(guard) = Clipboard::new() else {
                    continue;
                };
                if is_format_avail(CF_HDROP)
                    && clipboard_win::size(CF_HDROP).is_some_and(|n| n.get() <= MIB)
                    && clipboard_win::get::<Vec<PathBuf>, _>(FileList).is_ok_and(|paths| {
                        paths.iter().any(|path| path.starts_with(files.dir.path()))
                    })
                {
                    if let Some(seq) = seq_num() {
                        files.seq = seq;
                    }
                    continue;
                }
                drop(guard);
                active.take();
                break;
            });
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
}
