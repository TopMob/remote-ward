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

pub(super) fn validate_saved(
    snapshot: DisplayTopologySnapshot,
) -> Result<DisplayTopologySnapshot, String> {
    for path in &snapshot.paths {
        let source = &path.sourceInfo;
        let target = &path.targetInfo;
        // SAFETY: The snapshot is captured without QDC_VIRTUAL_MODE_AWARE. Check
        // both indices and identities before handing disk data to SetDisplayConfig.
        let (src, dst) = unsafe { (source.Anonymous.modeInfoIdx, target.Anonymous.modeInfoIdx) };
        let valid_source = snapshot.modes.get(src as usize).is_some_and(|mode| {
            mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                && mode.id == source.id
                && mode.adapterId == source.adapterId
        });
        let valid_target = dst == DISPLAYCONFIG_PATH_MODE_IDX_INVALID
            || snapshot.modes.get(dst as usize).is_some_and(|mode| {
                mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET
                    && mode.id == target.id
                    && mode.adapterId == target.adapterId
            });
        if path.flags & DISPLAYCONFIG_PATH_ACTIVE == 0 || !valid_source || !valid_target {
            return Err("Invalid saved display mode reference".into());
        }
    }
    Ok(snapshot)
}

fn archive(path: &Path, suffix: &str) -> Result<(), String> {
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes).map_err(|e| e.to_string())?;
    let backup = path.with_extension(format!("{:032x}.{suffix}", u128::from_le_bytes(bytes)));
    fs::rename(path, backup).map_err(|e| format!("Cannot archive display snapshot: {e}"))
}

pub(super) fn finish_live(path: &Path, active: &DisplayTopologySnapshot) -> Result<(), String> {
    let Some(bytes) = read(path).map_err(|e| e.to_string())? else {
        return Ok(());
    };
    let saved = decode(&bytes).and_then(validate_saved)?;
    finish(path, restored_disposition(&saved, active)?)
}

fn restored_disposition(
    saved: &DisplayTopologySnapshot,
    current: &DisplayTopologySnapshot,
) -> Result<Option<&'static str>, String> {
    if already_restored(saved, current) {
        Ok(None)
    } else if physical_layout(current, false).is_some() {
        tracing::warn!("Physical layout changed, retaining previous snapshot");
        Ok(Some("previous"))
    } else {
        Err("Cannot confirm physical display recovery, keeping snapshot".into())
    }
}

fn finish(path: &Path, disposition: Option<&str>) -> Result<(), String> {
    match disposition {
        Some(suffix) => archive(path, suffix),
        None => fs::remove_file(path).map_err(|e| format!("Cannot clear display snapshot: {e}")),
    }
}

pub(super) fn recover(
    path: &Path,
    mut active: impl FnMut() -> Result<DisplayTopologySnapshot, String>,
    restore: impl FnOnce(&DisplayTopologySnapshot) -> Result<(), String>,
    cleanup: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let Some(bytes) = read(path).map_err(|e| format!("Cannot read display snapshot: {e}"))? else {
        return Ok(());
    };
    let disposition = match decode(&bytes).and_then(validate_saved) {
        Err(reason) => {
            if physical_layout(&active()?, false).is_none() {
                return Err(format!(
                    "{reason}. Physical displays not confirmed, keeping snapshot"
                ));
            }
            tracing::warn!(%reason, "Archiving invalid display snapshot");
            Some("corrupt")
        }
        Ok(saved) => {
            if active().is_ok_and(|current| already_restored(&saved, &current)) {
                None
            } else {
                restore(&saved)?;
                restored_disposition(&saved, &active()?)?
            }
        }
    };
    if let Err(error) = cleanup() {
        tracing::warn!(%error, "Physical displays active, orphan removal unavailable");
    }
    finish(path, disposition)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy() -> Vec<u8> {
        use std::mem::offset_of;
        use windows::Win32::Devices::Display::DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI;
        let mut bytes = b"RWD1".to_vec();
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(2u32.to_le_bytes());
        let modes = 12 + size_of::<DISPLAYCONFIG_PATH_INFO>();
        bytes.resize(modes + 2 * size_of::<DISPLAYCONFIG_MODE_INFO>(), 0);
        let mut set =
            |at: usize, value: u32| bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        set(
            12 + offset_of!(DISPLAYCONFIG_PATH_INFO, flags),
            DISPLAYCONFIG_PATH_ACTIVE,
        );
        set(
            12 + offset_of!(DISPLAYCONFIG_PATH_INFO, targetInfo.Anonymous),
            1,
        );
        set(
            12 + offset_of!(DISPLAYCONFIG_PATH_INFO, targetInfo.targetAvailable),
            1,
        );
        set(
            12 + offset_of!(DISPLAYCONFIG_PATH_INFO, targetInfo.outputTechnology),
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI.0 as u32,
        );
        set(
            modes + offset_of!(DISPLAYCONFIG_MODE_INFO, infoType),
            DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE.0 as u32,
        );
        set(
            modes + offset_of!(DISPLAYCONFIG_MODE_INFO, Anonymous.sourceMode.width),
            1920,
        );
        set(
            modes + offset_of!(DISPLAYCONFIG_MODE_INFO, Anonymous.sourceMode.height),
            1080,
        );
        set(
            modes
                + size_of::<DISPLAYCONFIG_MODE_INFO>()
                + offset_of!(DISPLAYCONFIG_MODE_INFO, infoType),
            DISPLAYCONFIG_MODE_INFO_TYPE_TARGET.0 as u32,
        );
        bytes
    }

    fn physical() -> DisplayTopologySnapshot {
        decode(&legacy()).unwrap()
    }

    fn virtual_only() -> DisplayTopologySnapshot {
        let mut snapshot = physical();
        snapshot.paths[0].targetInfo.outputTechnology =
            windows::Win32::Devices::Display::DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL;
        snapshot
    }

    #[test]
    fn broken_snapshots_require_confirmed_physical_outputs_before_quarantine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("physical-v1.bin");
        let mut invalid_mode = legacy();
        invalid_mode[12 + std::mem::offset_of!(DISPLAYCONFIG_PATH_INFO, sourceInfo.Anonymous)] = 99;
        for bad in [
            vec![],
            b"RWD1".to_vec(),
            invalid_mode,
            vec![0; MAX_BYTES as usize + 10],
        ] {
            fs::write(&path, &bad).unwrap();
            for current in [Ok(virtual_only()), Err("query failed".to_owned())] {
                assert!(recover(
                    &path,
                    || current.clone(),
                    |_| unreachable!(),
                    || unreachable!()
                )
                .is_err());
                assert_eq!(fs::read(&path).unwrap(), bad);
            }
            recover(&path, || Ok(physical()), |_| unreachable!(), || Ok(())).unwrap();
            assert!(!path.exists());
            assert!(fs::read_dir(dir.path()).unwrap().flatten().any(|file| {
                file.path()
                    .extension()
                    .is_some_and(|suffix| suffix == "corrupt")
                    && fs::read(file.path()).unwrap() == bad
            }));
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 4);
    }

    #[test]
    fn recovery_preserves_the_last_snapshot_until_a_physical_output_returns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("physical-v1.bin");
        save(&path, legacy()).unwrap();
        let original = fs::read(&path).unwrap();
        for result in [Err("restore failed".into()), Ok(())] {
            assert!(recover(&path, || Ok(virtual_only()), |_| result, || unreachable!()).is_err());
            assert_eq!(fs::read(&path).unwrap(), original);
        }
        let mut observations = [virtual_only(), physical()].into_iter();
        recover(
            &path,
            || Ok(observations.next().unwrap()),
            |_| Ok(()),
            || Err("driver mismatch".into()),
        )
        .unwrap();
        assert!(!path.exists());
        fs::write(&path, legacy()).unwrap();
        recover(
            &path,
            || Ok(physical()),
            |_| unreachable!(),
            || Err("driver mismatch".into()),
        )
        .unwrap();
        assert!(!path.exists());
        recover(
            &path,
            || unreachable!(),
            |_| unreachable!(),
            || unreachable!(),
        )
        .unwrap();
    }

    #[test]
    fn uncertain_restore_keeps_snapshot_until_restart_confirms_physical_layout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("physical-v1.bin");
        save(&path, legacy()).unwrap();
        let original = fs::read(&path).unwrap();
        let mut mixed = physical();
        mixed.paths.extend(virtual_only().paths);
        for after in [Ok(mixed), Err("enumeration interrupted".into())] {
            let mut observations = [Ok(virtual_only()), after].into_iter();
            let result = recover(
                &path,
                || observations.next().unwrap(),
                |_| Ok(()),
                || unreachable!(),
            );
            assert!(result.is_err());
            assert_eq!(observations.len(), 0);
            assert_eq!(fs::read(&path).unwrap(), original);
        }
        let mut cleaned = false;
        recover(
            &path,
            || Ok(physical()),
            |_| unreachable!(),
            || {
                cleaned = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(cleaned);
        assert!(!path.exists());
    }

    #[test]
    fn fallback_to_a_different_physical_layout_archives_the_previous_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("physical-v1.bin");
        fs::write(&path, legacy()).unwrap();
        let mut changed = physical();
        changed.modes[0].Anonymous.sourceMode.width = 1280;
        recover(&path, || Ok(changed.clone()), |_| Ok(()), || Ok(())).unwrap();
        let backup = fs::read_dir(dir.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(backup.extension().unwrap(), "previous");
        assert_eq!(fs::read(backup).unwrap(), legacy());
    }

    #[test]
    fn live_teardown_requires_confirmed_physical_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("physical-v1.bin");
        fs::write(&path, legacy()).unwrap();
        assert!(finish_live(&path, &virtual_only()).is_err());
        assert_eq!(fs::read(&path).unwrap(), legacy());
        finish_live(&path, &physical()).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn indirect_wired_requires_matching_saved_topology() {
        let mut dock = physical();
        dock.paths[0].targetInfo.outputTechnology =
            windows::Win32::Devices::Display::DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED;
        assert!(already_restored(&dock, &dock));
        assert!(physical_layout(&dock, false).is_none());
        assert!(restored_disposition(&physical(), &dock).is_err());
    }

    #[test]
    fn target_ids_can_repeat_on_different_adapters() {
        let mut saved = physical();
        let mut second = physical();
        second.paths[0].sourceInfo.adapterId.LowPart = 2;
        second.paths[0].targetInfo.adapterId.LowPart = 2;
        second.paths[0].sourceInfo.Anonymous.modeInfoIdx = 2;
        second.paths[0].targetInfo.Anonymous.modeInfoIdx = 3;
        second.modes[0].Anonymous.sourceMode.position.x = 1920;
        for mode in &mut second.modes {
            mode.adapterId.LowPart = 2;
        }
        saved.paths.extend(second.paths);
        saved.modes.extend(second.modes);
        let mut reordered = saved.clone();
        reordered.paths.reverse();
        assert!(already_restored(&saved, &reordered));
        reordered.modes[2].Anonymous.sourceMode.position.x = 0;
        assert!(!already_restored(&saved, &reordered));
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
