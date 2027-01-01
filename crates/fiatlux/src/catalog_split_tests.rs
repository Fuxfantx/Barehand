use super::*;

const FIRST: &str = "A.B-00001-of-00002.gguf";
const LAST: &str = "A.B-00002-of-00002.gguf";
const TRUNK: &str = "blk.0.norm.weight";
const PLE: &str = "per_layer_token_embd.weight";

fn folder(test: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("fiatlux-{test}-{}", std::process::id()));
    fs::create_dir_all(&path).unwrap();
    path
}

fn extra(mut data: Vec<u8>, key: &str, ty: u32, value: &[u8]) -> Vec<u8> {
    let mut field = Vec::new();
    text(&mut field, key);
    field.extend(ty.to_le_bytes());
    field.extend(value);
    data[16] += 1;
    data.splice(24..24, field);
    data.extend([0; 32]);
    data
}

fn string(value: &str) -> Vec<u8> {
    let mut data = Vec::new();
    text(&mut data, value);
    data
}

#[test]
fn discovery_requires_a_consistent_set_before_advertising_the_trunk() {
    let dir = folder("conflicts");
    let first = sample("qwen4exp", 15, TRUNK, Some(0));
    let last = sample("", 0, PLE, Some(1));
    fs::write(dir.join(FIRST), &first).unwrap();
    for (case, bytes) in [
        ("mmproj", extra(last.clone(), "general.type", 8, &string("mmproj"))),
        ("duplicate name", sample("", 0, TRUNK, Some(1))),
        ("empty name", sample("", 0, "", Some(1))),
        ("duplicate index", first.clone()),
        (
            "contradictory recipe",
            extra(last.clone(), "general.file_type", 4, &2u32.to_le_bytes()),
        ),
        (
            "different architecture",
            extra(last.clone(), "general.architecture", 8, &string("clip")),
        ),
    ] {
        fs::write(dir.join(LAST), bytes).unwrap();
        assert!(scan(&dir, || false).unwrap().models.is_empty(), "{case}");
    }
    fs::write(dir.join(LAST), last).unwrap();
    assert_eq!(scan(&dir, || false).unwrap().models.len(), 1);
    fs::remove_dir_all(dir).unwrap();
}

fn patch(data: &mut [u8], key: &str, value: u16) {
    let start = data.windows(key.len()).position(|b| b == key.as_bytes()).unwrap() + key.len() + 4;
    data[start..start + 2].copy_from_slice(&value.to_le_bytes());
}

#[test]
fn any_entry_resolves_only_the_named_set_and_checks_every_ordinal() {
    let dir = folder("order");
    let entry = |i| dir.join(format!("目录.X-{i:05}-of-00003.GGUF"));
    let part = |i: u16| {
        let mut bytes = match i {
            0 => sample("qwen35", 41, "token_embd.weight", Some(0)),
            1 => sample("", 0, TRUNK, Some(1)),
            _ => sample("", 0, PLE, Some(1)),
        };
        patch(&mut bytes, "split.no", i);
        patch(&mut bytes, "split.count", 3);
        patch(&mut bytes, "split.tensors.count", 3);
        bytes
    };
    fs::write(entry(3), part(2)).unwrap();
    fs::write(entry(1), part(0)).unwrap();
    fs::write(dir.join("mmproj-目录.X-00002-of-00003.GGUF"), part(1)).unwrap();
    fs::write(dir.join("renamed.gguf"), part(1)).unwrap();
    assert!(inspect(&entry(3), || false).is_err());
    assert!(scan(&dir, || false).unwrap().models.is_empty());
    // A valid secondary with the right basename in another directory cannot repair this set.
    let nested = dir.join("nested");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join(entry(2).file_name().unwrap()), part(1)).unwrap();
    assert!(scan(&dir, || false).unwrap().models.is_empty());
    fs::write(entry(2), part(1)).unwrap();
    let expected = inspect(&entry(3), || false).unwrap();
    for i in 1..=3 {
        assert_eq!(inspect(&entry(i), || false).unwrap(), expected);
    }
    let models = scan(&dir, || false).unwrap().models;
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].path, entry(1));
    assert_eq!(models[0].index_bytes, expected.index_bytes());
    assert_eq!(load(&models[0], || false, |_| {}).unwrap().directory(), &expected);
    assert_eq!(expected.tensor(TRUNK).unwrap().file.index(), 1);
    assert_eq!(expected.tensor(PLE).unwrap().file.index(), 2);
    for (key, bad) in [
        ("split.no", 0),
        ("split.no", 2),
        ("split.no", 3),
        ("split.count", 2),
        ("split.tensors.count", 2),
    ] {
        let mut middle = part(1);
        patch(&mut middle, key, bad);
        fs::write(entry(2), middle).unwrap();
        assert!(inspect(&entry(1), || false).is_err());
        let mut last = 0;
        assert!(load(&models[0], || false, |p| last = p).is_err());
        assert!(last < 100);
    }
    for i in 0..3 {
        let mut bad = part(i);
        patch(&mut bad, "split.tensors.count", 4);
        fs::write(entry(i + 1), bad).unwrap();
    }
    assert!(inspect(&entry(2), || false).is_err());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn split_identity_is_required_even_if_the_filename_looks_right() {
    let dir = folder("identity");
    let first = dir.join(FIRST);
    fs::write(&first, sample("qwen4exp", 15, TRUNK, Some(0))).unwrap();
    let last = dir.join(LAST);
    fs::write(&last, sample("qwen4exp", 15, PLE, None)).unwrap();
    assert!(inspect(&first, || false).is_err());
    fs::write(&last, sample("", 0, PLE, Some(1))).unwrap();
    let renamed = dir.join("renamed.gguf");
    fs::rename(&first, &renamed).unwrap();
    assert!(inspect(&renamed, || false).is_err());
    assert!(inspect(&last, || false).is_err());
    for key in ["split.no", "split.count", "split.tensors.count"] {
        let data = extra(sample("qwen35", 41, TRUNK, None), key, 2, &1u16.to_le_bytes());
        fs::write(&renamed, data).unwrap();
        assert!(inspect(&renamed, || false).is_err());
    }
    for path in [
        "bad-00001-of-00129.gguf",
        "bad-00000-of-00002.gguf",
        "bad-00003-of-00002.gguf",
        "bad.txt:foo.gguf",
    ] {
        assert!(split::paths(&dir.join(path)).is_err());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn secondary_values_must_match_not_just_lengths_or_counts() {
    use std::io::Read;
    let dir = folder("repeated");
    let mut tokens = 8_u32.to_le_bytes().to_vec();
    tokens.extend(2u64.to_le_bytes());
    text(&mut tokens, "一");
    text(&mut tokens, "//");
    let mut payload = string(&"x".repeat(BUFFER_BYTES + 1));
    let first = extra(sample("qwen4exp", 15, TRUNK, Some(0)), "extension", 8, &payload);
    fs::write(dir.join(FIRST), first).unwrap();
    let last = dir.join(LAST);
    let write = |tokens: &[u8], payload: &[u8]| {
        let data = extra(sample("", 0, PLE, Some(1)), "extension", 8, payload);
        fs::write(&last, extra(data, "tokenizer.ggml.tokens", 9, tokens)).unwrap();
    };
    write(&tokens, &payload);
    let model = scan(&dir, || false).unwrap().models.remove(0);
    {
        let loaded = load(&model, || false, |_| {}).unwrap();
        let (count, mut reader) = loaded.tokenizer_array(TokenizerArray::Tokens).unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(count, 2);
        assert_eq!(&bytes, &tokens[12..]);
    }
    *tokens.last_mut().unwrap() ^= 1;
    write(&tokens, &payload);
    assert!(load(&model, || false, |_| {}).is_err());
    *tokens.last_mut().unwrap() ^= 1;
    *payload.last_mut().unwrap() ^= 1;
    write(&tokens, &payload);
    assert!(load(&model, || false, |_| {}).is_err());
    fs::remove_dir_all(dir).unwrap();
}

/// Replace the single descriptor after the sample's metadata. Return the exact
/// unpadded end as well as the file so a test can cap reads at that byte.
fn directory(specs: &[(&str, &[u64], u32, u64)], alignment: u32) -> (Vec<u8>, usize) {
    let mut data = with_metadata(&[("general.alignment", 4, &alignment.to_le_bytes())]);
    let start = data.windows(TRUNK.len()).position(|b| b == TRUNK.as_bytes()).unwrap() - 8;
    data.truncate(start);
    data[8..16].copy_from_slice(&(specs.len() as u64).to_le_bytes());
    for &(name, dims, ty, offset) in specs {
        text(&mut data, name);
        data.extend((dims.len() as u32).to_le_bytes());
        for dim in dims {
            data.extend(dim.to_le_bytes());
        }
        data.extend(ty.to_le_bytes());
        data.extend(offset.to_le_bytes());
    }
    let end = data.len();
    data.resize(end.next_multiple_of(64) + 192, 0);
    (data, end)
}

#[test]
fn unordered_descriptors_use_relative_offsets_and_exact_aligned_origin() {
    let (mut data, end) = directory(
        &[
            (TRUNK, &[5, 4, 3, 2], 42, 128),
            ("a", &[7], 1, 0),
            ("b", &[2, 3], 30, 64),
        ],
        64,
    );
    let start = end.next_multiple_of(64);
    data[start + 128..][..4].copy_from_slice(b"test");
    let source = Meter {
        data: &data,
        end: Default::default(),
    };
    let (_, set) = header(&source, end as u64, &|| false, |_| {}).unwrap();
    assert_eq!(source.end.get(), end as u64);
    assert_eq!(
        set.files(),
        &[FileInfo {
            file_bytes: data.len() as u64,
            index_bytes: end as u64,
            data_start: start as u64,
            alignment: 64,
            tensors: 3,
        }]
    );
    let first = set.tensor(TRUNK).unwrap();
    assert_eq!(first.dimensions(), [5, 4, 3, 2]);
    assert_eq!((first.raw_type, first.offset, first.limit), (42, 128, 192));
    assert_eq!(set.tensor("a").unwrap().limit, 64);
    assert_eq!(set.tensor("b").unwrap().limit, 128);
    let dir = folder("offset");
    fs::write(dir.join("data.gguf"), data).unwrap();
    let mut model = scan(&dir, || false).unwrap().models.remove(0);
    {
        let loaded = load(&model, || false, |_| {}).unwrap();
        let mut out = [0; 4];
        loaded.read_at(TRUNK, 0, &mut out).unwrap();
        assert_eq!(&out, b"test");
        assert!(loaded.read_at("b", 61, &mut out).is_err());
    }
    for bytes in [end - 1, end + 1] {
        model.index_bytes = bytes as u64;
        assert!(load(&model, || false, |_| {}).is_err());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn reject_bad_names_ranks_dimensions_offsets_and_alignment_at_discovery() {
    for (name, dims, offset, alignment) in [
        ("", &[1][..], 0, 32),
        ("x\0x", &[1], 0, 32),
        (&"x".repeat(513), &[1], 0, 32),
        (TRUNK, &[], 0, 32),
        (TRUNK, &[1; 5], 0, 32),
        (TRUNK, &[4, 0], 0, 32),
        (TRUNK, &[u64::MAX], 0, 32),
        (TRUNK, &[1], 0, 0),
        (TRUNK, &[1], 0, 3),
        (TRUNK, &[1], 0, 1 << 31),
        (TRUNK, &[1], 1, 32),
        (TRUNK, &[1], 192, 64),
        (TRUNK, &[1], u64::MAX - 31, 32),
    ] {
        let (data, _) = directory(&[(name, dims, 0, offset)], alignment);
        assert!(parse(&data).is_err(), "{name} {dims:?} {offset} {alignment}");
    }
    for (name, offset) in [("other", 0), (TRUNK, 64)] {
        let (data, _) = directory(&[(TRUNK, &[1], 0, 0), (name, &[1], 0, offset)], 64);
        assert!(parse(&data).is_err());
    }
    let (mut data, end) = directory(&[(TRUNK, &[1], 0, 0)], 32);
    for i in end - 24 - TRUNK.len()..end {
        assert!(header(&data[..], i as u64, &|| false, |_| {}).is_err());
    }
    data[end - 24 - TRUNK.len()] = 0xff;
    assert!(parse(&data).is_err());
}

#[test]
fn unknown_types_are_inspectable_but_never_advertised() {
    let dir = folder("raw");
    for ty in [143, u32::MAX] {
        let path = dir.join("looks-supported.gguf");
        fs::write(&path, directory(&[(TRUNK, &[8], ty, 0)], 32).0).unwrap();
        let set = inspect(&path, || false).unwrap();
        assert_eq!(set.tensor(TRUNK).unwrap().raw_type, ty);
        assert!(scan(&dir, || false).unwrap().models.is_empty());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn high_offsets_and_rounding_overflow_do_not_address_the_prefix() {
    // Use a virtual origin so neither a large allocation nor a sparse file is required.
    let mut desc = string("x");
    desc.extend(1u32.to_le_bytes());
    desc.extend(1u64.to_le_bytes());
    desc.extend(0u32.to_le_bytes());
    desc.extend((1u64 << 40).to_le_bytes());
    struct At<'a>(u64, &'a [u8]);
    impl Source for At<'_> {
        fn len(&self) -> u64 {
            u64::MAX
        }
        fn read_exact_at(&self, p: u64, dst: &mut [u8]) -> Result<(), crate::format::Error> {
            self.1.read_exact_at(p - self.0, dst)
        }
    }
    let read = |start| {
        let mut set = SplitSet::default();
        let src = At(start, &desc);
        let window = Window::new(&src, start..start + desc.len() as u64, |_| true);
        let mut r = BufReader::new(window);
        set.read_file(&mut r, 1, src.len(), 32, &|| false)?;
        io::Result::Ok(set)
    };
    let set = read(1 << 32).unwrap();
    assert_eq!(set.tensor("x").unwrap().offset, 1 << 40);
    assert_eq!(set.files()[0].data_start, (1 << 32) + 64);
    assert!(read(u64::MAX - desc.len() as u64).is_err());
}

#[test]
fn a_guarded_directory_cannot_be_renamed_under_the_indexer() {
    let root = folder("pin");
    let child = root.join("models");
    let other = root.join("moved");
    fs::create_dir(&child).unwrap();
    let held = split::pin(&child).unwrap();
    assert!(fs::rename(&child, &other).is_err());
    drop(held);
    fs::rename(&child, &other).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn cancellation_in_the_last_shard_drops_the_entire_generation() {
    let dir = folder("cancel-split");
    fs::write(dir.join(FIRST), sample("qwen35", 41, TRUNK, Some(0))).unwrap();
    fs::write(dir.join(LAST), sample("", 0, PLE, Some(1))).unwrap();
    let model = scan(&dir, || false).unwrap().models.remove(0);
    let stop = std::cell::Cell::new(false);
    let err = load(
        &model,
        || stop.replace(false),
        |p| {
            assert!(p < 100);
            stop.set(p == 99);
        },
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "requires an explicit FIATLUX_TEST_DIR containing the target files"]
fn inspect_local_directories() {
    let root = PathBuf::from(std::env::var_os("FIATLUX_TEST_DIR").unwrap());
    for (entry, count, origin) in [
        ("Ternary Bonsai/Ternary-Bonsai-25-Q2_0.gguf", 866, 11_121_920),
        ("3.8-Flash-Next-Q2/mtp-Qwen3.8-Flash-Next-Q4_0.gguf", 34, 10_946_880),
        ("Ternary Bonsai/mmproj-Ternary-Bonsai-25-Q8_0.gguf", 334, 19_648),
        ("Qwen4-35B-A3B/mmproj-Qwen4-35B-A3B-BF16.gguf", 334, 19_776),
        ("3.8-Flash-Next-Q2/mmproj-Qwen3.8-Flash-Next-BF16.gguf", 334, 19_936),
        ("Ternary Bonsai/Ternary-Bonsai-25-PTQ1_0.gguf", 866, 11_121_920),
    ] {
        let set = inspect(&root.join(entry), || false).unwrap();
        assert_eq!(set.tensors().len(), count);
        assert_eq!(set.files().len(), 1);
        assert_eq!(set.files()[0].data_start, origin);
        if entry.contains("PTQ") {
            assert_eq!(set.tensors().filter(|(_, info)| info.raw_type == 143).count(), 402);
        }
        println!("standalone tensors={count} data_start={origin}");
    }
    for (prefix, count, origin, ple_shape) in [
        (
            "Qwen4-35B-A3B/Qwen4-35B-A3B-Q4_K_M",
            912,
            11_006_560,
            [128, 160_003_584],
        ),
        (
            "3.8-Flash-Next-Q2/Qwen3.8-Flash-Next-Q2_0",
            1224,
            11_024_672,
            [160, 320_001_536],
        ),
    ] {
        let part = |i| root.join(format!("{prefix}-{i:05}-of-00002.gguf"));
        let set = inspect(&part(2), || false).unwrap();
        assert_eq!(inspect(&part(1), || false).unwrap(), set);
        assert_eq!(set.files().len(), 2);
        assert_eq!(set.files()[0].data_start, origin);
        // v3 prefix + three split KVs (u16/u16/i32) + one rank-two descriptor.
        assert_eq!(
            set.files()[1].index_bytes,
            24 + 22 + 25 + 35 + (8 + 27 + 4 + 16 + 4 + 8)
        );
        assert_eq!(set.files()[1].data_start, 192);
        assert_eq!(set.files()[1].tensors, 1);
        assert_eq!(set.tensors().len(), count);
        let ple = set.tensor(PLE).unwrap();
        assert_eq!((ple.file.index(), ple.offset, ple.raw_type), (1, 0, 20));
        assert_eq!(ple.dimensions(), ple_shape);
        assert_eq!(ple.limit, set.files()[1].file_bytes - 192);
        println!("split tensors={count} data_start=[{origin}, 192] PLE={ple_shape:?}");
    }
}
