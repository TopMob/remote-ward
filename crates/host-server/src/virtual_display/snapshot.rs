use super::*;
use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
};

const MAX_BYTES: u64 = 256 * 1024;

pub(super) fn save(path: &Path, mut bytes: Vec<u8>) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::other("Missing snapshot directory"))?;
    fs::create_dir_all(parent)?;
    if !bytes.starts_with(b"RWD1") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected RWD1 payload",
        ));
    }
    bytes[..4].copy_from_slice(b"RWD2");
    bytes.extend(crc32fast::hash(&bytes).to_le_bytes());
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(&bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path).map_err(|e| e.error)?;
    Ok(())
}

pub(super) fn read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

pub(super) fn decode(bytes: &[u8]) -> Result<DisplayTopologySnapshot, String> {
    if bytes.len() < 12 || bytes.len() as u64 > MAX_BYTES {
        return Err("Invalid topology length".into());
    }
    let bytes = match &bytes[..4] {
        b"RWD1" => bytes,
        b"RWD2" if bytes.len() >= 16 => {
            let (payload, checksum) = bytes.split_at(bytes.len() - 4);
            if checksum != crc32fast::hash(payload).to_le_bytes() {
                return Err("Topology checksum mismatch".into());
            }
            payload
        }
        _ => return Err("Invalid topology header".into()),
    };
    let np = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let nm = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    if !(1..=256).contains(&np)
        || nm > 1024
        || bytes.len()
            != 12
                + np * size_of::<DISPLAYCONFIG_PATH_INFO>()
                + nm * size_of::<DISPLAYCONFIG_MODE_INFO>()
    {
        return Err("Invalid topology size".into());
    }
    let (a, b) = bytes[12..].split_at(np * size_of::<DISPLAYCONFIG_PATH_INFO>());
    // SAFETY: Both Win32 structures consist solely of integer fields, integer
    // newtypes and unions. All bit patterns are valid. Sizes were checked above.
    unsafe {
        Ok(DisplayTopologySnapshot {
            paths: a
                .chunks_exact(size_of::<DISPLAYCONFIG_PATH_INFO>())
                .map(|x| {
                    x.as_ptr()
                        .cast::<DISPLAYCONFIG_PATH_INFO>()
                        .read_unaligned()
                })
                .collect(),
            modes: b
                .chunks_exact(size_of::<DISPLAYCONFIG_MODE_INFO>())
                .map(|x| {
                    x.as_ptr()
                        .cast::<DISPLAYCONFIG_MODE_INFO>()
                        .read_unaligned()
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy() -> Vec<u8> {
        let mut bytes = b"RWD1".to_vec();
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(0u32.to_le_bytes());
        bytes.resize(12 + size_of::<DISPLAYCONFIG_PATH_INFO>(), 0);
        bytes
    }

    #[test]
    fn snapshots_are_bounded_checked_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("physical-v1.bin");
        assert!(read(&path).unwrap().is_none());
        assert!(save(Path::new(""), legacy()).is_err());
        assert!(save(&path, Vec::new()).is_err());
        assert_eq!(decode(&legacy()).unwrap().paths.len(), 1);
        save(&path, legacy()).unwrap();
        let mut original = read(&path).unwrap().unwrap();
        assert_eq!(&original[..4], b"RWD2");
        assert!(decode(&original).is_ok());
        assert!(save(&path, legacy()).is_err());
        assert_eq!(read(&path).unwrap().unwrap(), original);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        for end in 0..original.len() {
            assert!(decode(&original[..end]).is_err());
        }
        original[12] ^= 1;
        assert!(decode(&original).is_err());
        fs::File::create(&path)
            .unwrap()
            .set_len(MAX_BYTES * 2)
            .unwrap();
        let oversized = read(&path).unwrap().unwrap();
        assert_eq!(oversized.len() as u64, MAX_BYTES + 1);
        assert!(decode(&oversized).is_err());
    }
}
