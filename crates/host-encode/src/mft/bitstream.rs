use super::{Answer, EncodeError, Result, VideoCodec};

pub(super) const MAX_UNIT: usize =
    core_protocol::DEFAULT_MAX_PAYLOAD_SIZE * core_protocol::MAX_PACKETS_PER_FRAME;

fn length_prefixed(mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        let Some((length, payload)) = bytes.split_first_chunk::<4>() else {
            return false;
        };
        let len = u32::from_be_bytes(*length) as usize;
        if len == 0 || len > payload.len() {
            return false;
        }
        bytes = &payload[len..];
    }
    true
}

fn annex_b(bytes: &mut [u8]) -> Result<()> {
    if bytes.starts_with(&[0, 0, 0, 1]) {
        return Ok(());
    }
    if !length_prefixed(bytes) {
        return if bytes.starts_with(&[0, 0, 1]) {
            Ok(())
        } else {
            Err(EncodeError::Unsupported("invalid MFT NAL length"))
        };
    }
    let mut rest = bytes;
    while let Some((length, payload)) = rest.split_first_chunk_mut::<4>() {
        let len = u32::from_be_bytes(*length) as usize;
        *length = [0, 0, 0, 1];
        rest = &mut payload[len..];
    }
    Ok(())
}

pub(super) fn finish_unit(
    codec: VideoCodec,
    mut bytes: Vec<u8>,
    headers: &[u8],
    refresh: bool,
) -> Answer {
    if bytes.is_empty() || bytes.len() > MAX_UNIT {
        return Err(EncodeError::Unsupported("invalid MFT frame size"));
    }
    annex_b(&mut bytes)?;
    let mut key = crate::nvenc::has_refresh_headers(codec, &bytes);
    if refresh && !key && !headers.is_empty() {
        if headers.len() > MAX_UNIT - bytes.len() {
            return Err(EncodeError::Unsupported("MFT refresh exceeds packet limit"));
        }
        let mut unit = Vec::with_capacity(headers.len() + bytes.len());
        unit.extend_from_slice(headers);
        annex_b(&mut unit)?;
        unit.extend_from_slice(&bytes);
        bytes = unit;
        key = crate::nvenc::has_refresh_headers(codec, &bytes);
    }
    if refresh && !key {
        return Err(EncodeError::Unsupported("MFT missing Annex B IDR"));
    }
    Ok((bytes, key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use VideoCodec::HEVC;

    const HEADERS: &[u8] = &[0, 0, 1, 64, 1, 4, 0, 0, 1, 66, 1, 4, 0, 0, 1, 68, 1, 4];

    #[test]
    fn hevc_refresh_requires_all_parameter_sets_before_the_first_idr() {
        for kind in [38, 40] {
            let idr = [0, 0, 0, 3, kind, 1, 128];
            let (unit, key) = finish_unit(HEVC, idr.to_vec(), HEADERS, true).unwrap();
            assert!(key);
            assert_eq!(&unit[..HEADERS.len()], HEADERS);
            assert_eq!(&unit[HEADERS.len()..], &[0, 0, 0, 1, kind, 1, 128]);
            assert_eq!(
                finish_unit(HEVC, unit.clone(), HEADERS, true).unwrap(),
                (unit, true)
            );
            for i in [0, 6, 12] {
                let mut missing = HEADERS.to_vec();
                missing.drain(i..i + 6);
                assert!(finish_unit(HEVC, idr.to_vec(), &missing, true).is_err());
            }
        }
        let delta = vec![0, 0, 1, 2, 1, 128];
        assert!(!finish_unit(HEVC, delta.clone(), HEADERS, false).unwrap().1);
        assert!(finish_unit(HEVC, delta, HEADERS, true).is_err());
        assert!(finish_unit(HEVC, vec![0, 0, 1, 42, 1, 128], HEADERS, true).is_err());
    }

    #[test]
    fn convert_lengths_without_confusing_them_with_short_start_codes() {
        let mut sample = vec![0, 0, 1, 0, 2, 1, 128];
        sample.resize(260, 5);
        sample.extend_from_slice(&[0, 0, 0, 3, 2, 1, 128]);
        annex_b(&mut sample).unwrap();
        assert_eq!(&sample[..4], &[0, 0, 0, 1]);
        assert_eq!(&sample[260..264], &[0, 0, 0, 1]);
        for invalid in [
            vec![],
            vec![0, 0, 0, 0],
            vec![0, 0, 0, 6, 1],
            vec![0, 0, 0, 3, 2, 1, 128, 0],
        ] {
            assert!(finish_unit(HEVC, invalid, &[], false).is_err());
        }
    }

    #[test]
    fn header_insertion_obeys_fragment_limit() {
        let mut idr = vec![0, 0, 1, 40, 1, 128];
        idr.resize(MAX_UNIT - HEADERS.len(), 1);
        assert_eq!(
            finish_unit(HEVC, idr.clone(), HEADERS, true)
                .unwrap()
                .0
                .len(),
            MAX_UNIT
        );
        idr.push(1);
        assert!(finish_unit(HEVC, idr, HEADERS, true).is_err());
    }
}
