use super::Error;
use super::gguf::{FixedHeader, read_fixed};
use super::source::{FileSource, Source};
use std::cell::Cell;
use std::{fs, io};

// Independent wire sample. Neither the tensor directory nor the KV pairs follow it.
const HEADER: [u8; 24] = [
    b'G', b'G', b'U', b'F', 3, 0, 0, 0, 0x56, 0x34, 1, 0, 0, 0, 0, 0, 0x78, 0x12, 0, 0, 0, 0, 0, 0,
];

#[test]
fn fixed_is_little_endian_and_requires_all_24_bytes() {
    assert_eq!(
        read_fixed(&HEADER[..]).unwrap(),
        FixedHeader {
            tensors: 0x13456,
            kv: 0x1278
        }
    );
    for n in 0..24 {
        assert!(matches!(read_fixed(&HEADER[..n]), Err(Error::ShortRead {
            offset: 0, expected: 24, actual
        }) if actual == n as u64));
    }
}

#[test]
fn no_swapped_or_unsupported_header() {
    let mut h = HEADER;
    h[..4].reverse();
    assert!(
        matches!(read_fixed(&h[..]), Err(Error::Magic { offset: 0, expected, actual })
        if &expected == b"GGUF" && &actual == b"FUGG")
    );
    for v in [0, 2, 4, 3_u32.swap_bytes(), u32::MAX] {
        let mut h = HEADER;
        h[4..8].copy_from_slice(&v.to_le_bytes());
        assert!(matches!(read_fixed(&h[..]), Err(Error::Version { offset: 4, expected: 3, actual }) if actual == v));
    }
}

#[test]
fn counts_use_the_full_width_and_catalog_limits() {
    for (pos, min, max) in [(8, 1, 100_000), (16, 0, 16_384)] {
        for n in [0_u64, min, max, max + 1, (1 << 32) + 1, u64::MAX] {
            let mut h = HEADER;
            h[pos..pos + 8].copy_from_slice(&n.to_le_bytes());
            let result = read_fixed(&h[..]);
            if (min..=max).contains(&n) {
                assert!(result.is_ok());
            } else {
                assert!(matches!(result, Err(Error::Count {offset, min: lo, max: hi, actual})
                    if (offset, lo, hi, actual) == (pos as u64, min, max, n)));
            }
        }
    }
}

struct Probe<F>(F);

impl<F: Fn(u64, &mut [u8]) -> io::Result<usize>> Source for Probe<F> {
    fn len(&self) -> u64 {
        u64::MAX
    }

    fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> Result<(), Error> {
        super::source::read_exact(self.len(), offset, dst, &self.0)
    }
}

#[test]
fn fixed_work_is_independent_of_the_counts_or_file_size() {
    let calls = Cell::new(0);
    let source = Probe(|offset, dst: &mut [u8]| {
        assert_eq!((offset, dst.len()), (0, 24));
        calls.set(calls.get() + 1);
        dst.copy_from_slice(&HEADER);
        dst[8..16].copy_from_slice(&100_000u64.to_le_bytes());
        dst[16..].copy_from_slice(&16_384u64.to_le_bytes());
        Ok(24)
    });
    assert_eq!(
        read_fixed(&source).unwrap(),
        FixedHeader {
            tensors: 100_000,
            kv: 16_384
        }
    );
    assert_eq!(calls.get(), 1);
}

#[test]
fn short_reads_advance_only_on_progress_and_stop_at_zero() {
    let calls = Cell::new(0);
    let source = Probe(|offset, dst: &mut [u8]| {
        calls.set(calls.get() + 1);
        match calls.get() {
            1 => return Err(io::ErrorKind::Interrupted.into()),
            2..=6 => assert_eq!(offset, (calls.get() - 2) * 5),
            _ => panic!("retried after EOF"),
        }
        let n = if offset == 20 { 0 } else { 5 };
        dst[..n].copy_from_slice(&HEADER[offset as usize..][..n]);
        Ok(n)
    });
    assert!(matches!(
        read_fixed(&source),
        Err(Error::ShortRead {
            offset: 0,
            expected: 24,
            actual: 20
        })
    ));
    assert_eq!(calls.get(), 6);
}

#[test]
fn ranges_are_checked_before_io_and_never_narrowed() {
    const BASE: u64 = (1 << 32) + 41;
    let calls = Cell::new(0);
    let source = Probe(|offset, dst: &mut [u8]| {
        calls.set(calls.get() + 1);
        assert_eq!(offset, BASE + calls.get() - 1);
        dst[0] = offset as u8;
        Ok(1)
    });
    let mut buf = [0; 3];
    source.read_exact_at(BASE, &mut buf).unwrap();
    assert_eq!(buf, [41, 42, 43]);
    source.read_exact_at(u64::MAX, &mut []).unwrap();
    assert!(matches!(
        source.read_exact_at(u64::MAX - 2, &mut buf),
        Err(Error::Overflow { .. })
    ));
    assert_eq!(calls.get(), 3);
    assert!(matches!(
        HEADER.read_exact_at(23, &mut buf),
        Err(Error::ShortRead {
            offset: 23,
            expected: 3,
            actual: 1
        })
    ));
    assert!(HEADER.read_exact_at(25, &mut []).is_err());
}

#[test]
fn file_length_is_a_snapshot_but_not_a_promise_of_progress() {
    let path = std::env::temp_dir().join(format!("fiatlux-f01-{}.gguf", std::process::id()));
    let mut writer = fs::File::create_new(&path).unwrap();
    io::Write::write_all(&mut writer, &HEADER).unwrap();
    let reader = fs::File::open(&path).unwrap();
    let snapshot = reader.metadata().unwrap();
    let file = FileSource::new(reader, &snapshot);
    writer.set_len(32).unwrap();
    assert!(file.read_exact_at(24, &mut [0]).is_err());
    assert_eq!(read_fixed(&file).unwrap(), read_fixed(&HEADER[..]).unwrap());
    writer.set_len(8).unwrap();
    assert_eq!(file.len(), 24);
    assert!(matches!(
        read_fixed(&file),
        Err(Error::ShortRead {
            offset: 0,
            expected: 24,
            actual: 8
        })
    ));
    drop((writer, file));
    fs::remove_file(path).unwrap();
}

#[test]
fn final_valid_range_and_non_retryable_io_errors_keep_absolute_offsets() {
    let source = Probe(|at, dst: &mut [u8]| {
        dst[0] = (u64::MAX - at) as u8;
        Ok(1)
    });
    let mut tail = [0; 3];
    source.read_exact_at(u64::MAX - 3, &mut tail).unwrap();
    assert_eq!(tail, [3, 2, 1]);

    let source = Probe(|at, _: &mut [u8]| match at {
        100 => Ok(2),
        102 => Err(io::ErrorKind::PermissionDenied.into()),
        _ => panic!("unexpected read"),
    });
    let error = source.read_exact_at(100, &mut tail).unwrap_err();
    assert!(matches!(error, Error::Io { offset: 102, .. }));
    assert_eq!(io::Error::from(error).kind(), io::ErrorKind::PermissionDenied);
}
