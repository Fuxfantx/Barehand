use super::*;
use crate::format::source::{BUFFER_BYTES, Window};
use std::cell::Cell;
use std::io::BufReader;

fn string(data: &[u8]) -> Vec<u8> {
    let mut out = (data.len() as u64).to_le_bytes().to_vec();
    out.extend(data);
    out
}

fn pair(key: &[u8], tag: u32, value: &[u8]) -> Vec<u8> {
    let mut out = string(key);
    out.extend(tag.to_le_bytes());
    out.extend(value);
    out
}

fn items(tag: u32, count: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = tag.to_le_bytes().to_vec();
    out.extend(count.to_le_bytes());
    out.extend(payload);
    out
}

fn parse(data: &[u8], count: u64) -> io::Result<Metadata> {
    let window = Window::new(data, 0..data.len() as u64, |_| true);
    // Force even the length prefixes across refills on the small cases.
    let capacity = if data.len() < 1024 { 7 } else { BUFFER_BYTES };
    let mut r = BufReader::with_capacity(capacity, window);
    let kv = read(&mut r, count, &|| false, |k| (k != "raw").then_some(MAX_STRING))?;
    assert_eq!(r.remaining(), 0);
    Ok(kv)
}

#[test]
fn scalar_widths_and_conversions_are_exact() {
    for (tag, width, min, max) in [
        (0, 1, 0, u8::MAX as i128),
        (1, 1, i8::MIN as i128, i8::MAX as i128),
        (2, 2, 0, u16::MAX as i128),
        (3, 2, i16::MIN as i128, i16::MAX as i128),
        (4, 4, 0, u32::MAX as i128),
        (5, 4, i32::MIN as i128, i32::MAX as i128),
        (10, 8, 0, u64::MAX as i128),
        (11, 8, i64::MIN as i128, i64::MAX as i128),
    ] {
        for n in [min, 0, max] {
            let kv = parse(&pair(b"k", tag, &n.to_le_bytes()[..width]), 1).unwrap();
            let expected = if min < 0 {
                Value::Signed(n as i64)
            } else {
                Value::Unsigned(n as u64)
            };
            assert_eq!(kv.get("k").unwrap().1, expected);
            match u32::try_from(n) {
                Ok(n) => assert_eq!(kv.number("k").unwrap(), Some(n)),
                Err(_) => assert_eq!(kv.number("k").unwrap_err().kind(), io::ErrorKind::InvalidData),
            }
        }
    }
    for (tag, bytes, expected) in [
        (7, vec![0], Value::Bool(false)),
        (7, vec![1], Value::Bool(true)),
        (6, f32::MIN.to_le_bytes().to_vec(), Value::F32(f32::MIN)),
        (12, f64::MAX.to_le_bytes().to_vec(), Value::F64(f64::MAX)),
    ] {
        let kv = parse(&pair(b"k", tag, &bytes), 1).unwrap();
        assert_eq!(kv.get("k").unwrap().1, expected);
        assert!(kv.number("k").is_err());
        assert_eq!(kv.number("absent").unwrap(), None);
    }
    let bits = 0x7ff8_0000_0000_0001_u64;
    let kv = parse(&pair(b"k", 12, &bits.to_le_bytes()), 1).unwrap();
    assert!(matches!(kv.get("k").unwrap().1, Value::F64(n) if n.to_bits() == bits));
}

#[test]
fn key_text_and_opaque_bytes_have_distinct_rules() {
    let mut data = pair("名".as_bytes(), 8, &string(b""));
    data.extend(pair(b"raw", 8, &string(&[255, 0])));
    let mut kv = parse(&data, 2).unwrap();
    assert_eq!(kv.take_text("名").unwrap().as_deref(), Some(""));
    let end = data.len() as u64;
    assert_eq!(kv.get("raw").unwrap().1, Value::Bytes(end - 2..end));
    for key in [&b""[..], &[255], b"x\0y", &[b'a'; 1025]] {
        assert!(parse(&pair(key, 0, &[0]), 1).is_err());
    }
    assert!(parse(&pair(&[b'a'; 1024], 8, &string(b"")), 1).is_ok());
    assert!(parse(&pair(b"k", 8, &string(&[255])), 1).is_err());
    for len in [MAX_STRING + 1, u64::MAX] {
        for key in [&b"raw"[..], b"k"] {
            assert_eq!(
                parse(&pair(key, 8, &len.to_le_bytes()), 1).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }
}

#[test]
fn array_spans_exclude_descriptors_and_truncation_never_succeeds() {
    for (tag, width) in [
        (0, 1),
        (1, 1),
        (2, 2),
        (3, 2),
        (4, 4),
        (5, 4),
        (6, 4),
        (7, 1),
        (10, 8),
        (11, 8),
        (12, 8),
    ] {
        let data = pair(b"a", 9, &items(tag, 2, &vec![1; 2 * width]));
        let kv = parse(&data, 1).unwrap();
        let Value::Array(a) = &kv.get("a").unwrap().1 else {
            panic!()
        };
        assert_eq!((a.count, a.bytes.clone()), (2, 25..data.len() as u64));
        assert!(parse(&data[..data.len() - 1], 1).is_err());
    }
    let payload = [string(&[]), string(&[255, 0, 254])].concat();
    let data = pair(b"a", 9, &items(8, 2, &payload));
    let a = parse(&data, 1).unwrap().take_array("a", Kind::String).unwrap().unwrap();
    assert_eq!((a.count, a.bytes), (2, 25..44));
    for n in 0..data.len() {
        assert!(parse(&data[..n], 1).is_err());
    }
    for bad in [
        items(7, 2, &[1, 2]),
        items(13, 0, &[]),
        items(u32::MAX, 1, &[]),
        items(8, 1, &u64::MAX.to_le_bytes()),
        items(12, u64::MAX, &[]),
    ] {
        assert_eq!(
            parse(&pair(b"a", 9, &bad), 1).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}

#[test]
fn in_buffer_and_split_strings_observe_the_same_boundaries_and_error_offset() {
    let mut payload = Vec::new();
    for i in 0..4103 {
        payload.extend(string(&[255; 31][..i % 32]));
    }
    let mut data = pair(b"a", 9, &items(8, 4103, &payload));
    let end = data.len() as u64;
    data.extend(pair(b"z", 0, &[42]));
    let mut bad = data.clone();
    let at = end - 8 - (4102 % 32);
    bad[at as usize..][..8].copy_from_slice(&u64::MAX.to_le_bytes());
    for capacity in [1, 7, 8, 9, 31, 128, BUFFER_BYTES] {
        let decode = |bytes: &[u8]| {
            let window = Window::new(bytes, 0..bytes.len() as u64, |_| true);
            let mut r = BufReader::with_capacity(capacity, window);
            read(&mut r, 2, &|| false, |_| None)
        };
        let mut fields = decode(&data).unwrap();
        assert_eq!(fields.take_array("a", Kind::String).unwrap().unwrap().bytes, 25..end);
        assert_eq!(fields.number("z").unwrap(), Some(42));
        let err = decode(&bad).unwrap_err();
        assert!(matches!(err.get_ref().unwrap().downcast_ref::<Error>(),
            Some(Error::Count { offset, actual: u64::MAX, .. }) if *offset == at));
    }
}

#[test]
fn nested_arrays_have_one_shared_depth_and_work_limit() {
    let mut payload = items(9, 2, &[items(8, 0, &[]), items(0, 1, &[1])].concat());
    for _ in 2..MAX_DEPTH {
        payload = items(9, 1, &payload);
    }
    let data = pair(b"a", 9, &payload);
    assert!(parse(&data, 1).is_ok());
    assert!(parse(&data[..data.len() - 1], 1).is_err());
    assert!(parse(&pair(b"a", 9, &items(9, 1, &payload)), 1).is_err());
    let nested = items(9, 1, &items(0, MAX_ELEMENTS, &[]));
    let err = parse(&pair(b"a", 9, &nested), 1).unwrap_err();
    assert!(matches!(
        err.get_ref().unwrap().downcast_ref::<Error>(),
        Some(Error::Count {
            actual: MAX_ELEMENTS,
            ..
        })
    ));
}

#[test]
fn allocation_and_work_limits_apply_across_keys_before_payload_reads() {
    let mut data = pair(b"a", 8, &string(&vec![b'a'; MAX_STRING as usize]));
    data.extend(pair(b"b", 8, &string(&vec![b'b'; (MAX_STRING - 2) as usize])));
    assert!(parse(&data, 2).is_ok());
    data.extend(pair(b"c", 0, &[0]));
    assert_eq!(parse(&data, 3).unwrap_err().kind(), io::ErrorKind::InvalidData);

    let mut data = pair(b"a", 9, &items(1, MAX_ELEMENTS, &[]));
    data.resize(data.len() + MAX_ELEMENTS as usize, 0);
    assert!(parse(&data, 1).is_ok());
    data.extend(pair(b"b", 9, &items(7, 1, &[])));
    assert_eq!(parse(&data, 2).unwrap_err().kind(), io::ErrorKind::InvalidData);
}

#[test]
fn lazy_fixed_arrays_consume_the_budget_but_not_payload_reads() {
    let size = (2 * BUFFER_BYTES) as u64;
    let mut data = pair(b"a", 9, &items(4, size / 4, &vec![0; size as usize]));
    let end = data.len() as u64;
    data.extend(pair(b"z", 0, &[42]));
    let mut calls = Vec::new();
    let window = Window::new(&data[..], 0..data.len() as u64, |pos| {
        calls.push(pos);
        true
    });
    let mut r = BufReader::with_capacity(BUFFER_BYTES, window);
    let mut kv = read(&mut r, 2, &|| false, |_| None).unwrap();
    assert_eq!(kv.take_array("a", Kind::U32).unwrap().unwrap().bytes, 25..end);
    assert_eq!(kv.number("z").unwrap(), Some(42));
    assert_eq!(r.position(), data.len() as u64);
    assert_eq!(calls, [0, end]);
    let window = Window::new(&data[..], 0..end - 1, |_| true);
    let mut r = BufReader::with_capacity(BUFFER_BYTES, window);
    assert!(read(&mut r, 1, &|| false, |_| None).is_err());
    assert_eq!(r.position(), 25);
}

#[test]
fn variable_array_work_can_be_cancelled_inside_one_buffer() {
    let mut data = pair(b"a", 9, &items(8, 6000, &[]));
    data.resize(data.len() + 6000 * 8, 0);
    let window = Window::new(&data[..], 0..data.len() as u64, |_| true);
    let mut r = BufReader::with_capacity(BUFFER_BYTES, window);
    let polls = Cell::new(0);
    let cancelled = || {
        polls.set(polls.get() + 1);
        polls.get() == 3
    };
    let err = read(&mut r, 1, &cancelled, |_| None).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert_eq!(r.position(), 25 + 4096 * 8);
}

/// Known fixture bounds are independent of the parser. Do not read even one
/// buffer of tensor data or materialize the chat template on this path.
#[test]
#[ignore = "requires the three first shards under FIATLUX_TEST_DIR"]
fn inspect_local_metadata() {
    use crate::format::gguf::{FIXED_BYTES, read_fixed};
    use crate::format::source::FileSource;
    use std::fs::File;
    use std::path::PathBuf;

    let root = PathBuf::from(std::env::var_os("FIATLUX_TEST_DIR").unwrap());
    for (file, data_start, arch, split_total, pre, template_len) in [
        (
            "Ternary Bonsai/Ternary-Bonsai-25-Q2_0.gguf",
            11_121_920,
            "qwen35",
            None,
            "qwen35",
            8952,
        ),
        (
            "Qwen4-35B-A3B/Qwen4-35B-A3B-Q4_K_M-00001-of-00002.gguf",
            11_006_560,
            "qwen4exp",
            Some(912),
            "qwen4",
            11373,
        ),
        (
            "3.8-Flash-Next-Q2/Qwen3.8-Flash-Next-Q2_0-00001-of-00002.gguf",
            11_024_672,
            "qwen4exp",
            Some(1224),
            "qwen35",
            9993,
        ),
    ] {
        let file = File::open(root.join(file)).unwrap();
        let stat = file.metadata().unwrap();
        let source = FileSource::new(file, &stat);
        let fixed = read_fixed(&source).unwrap();
        let window = Window::new(&source, FIXED_BYTES as u64..data_start, |_| true);
        let mut r = BufReader::with_capacity(BUFFER_BYTES, window);
        let mut fields = read(&mut r, fixed.kv, &|| false, |key| {
            matches!(
                key,
                "general.architecture" | "tokenizer.ggml.model" | "tokenizer.ggml.pre"
            )
            .then_some(64)
        })
        .unwrap();
        assert_eq!(fields.take_text("general.architecture").unwrap().as_deref(), Some(arch));
        assert_eq!(fields.number("split.no").unwrap(), split_total.map(|_| 0));
        assert_eq!(fields.number("split.count").unwrap(), split_total.map(|_| 2));
        assert_eq!(fields.number("split.tensors.count").unwrap(), split_total);
        assert_eq!(
            fields.take_text("tokenizer.ggml.model").unwrap().as_deref(),
            Some("gpt2")
        );
        assert_eq!(fields.take_text("tokenizer.ggml.pre").unwrap().as_deref(), Some(pre));
        for (key, kind, count) in [
            ("tokenizer.ggml.tokens", Kind::String, 248_320),
            ("tokenizer.ggml.token_type", Kind::I32, 248_320),
            ("tokenizer.ggml.merges", Kind::String, 247_587),
        ] {
            let a = fields.take_array(key, kind).unwrap().unwrap();
            assert_eq!(a.count, count);
            assert!(a.bytes.start < a.bytes.end && a.bytes.end <= r.position());
        }
        let Value::Bytes(span) = &fields.get("tokenizer.chat_template").unwrap().1 else {
            panic!()
        };
        assert_eq!(span.end - span.start, template_len);
        println!("{arch} split_total={split_total:?} tokenizer=gpt2/{pre} template_bytes={template_len}");
    }
}
