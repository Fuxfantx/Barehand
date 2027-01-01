use super::*;
use crate::format::gguf::{u32le, u64le};

fn text(data: &mut Vec<u8>, s: &str) {
    data.extend((s.len() as u64).to_le_bytes());
    data.extend(s.as_bytes());
}
fn sample(arch: &str, ty: u32, role: &str, shard: Option<u16>) -> Vec<u8> {
    let mut data = b"GGUF".to_vec();
    data.extend(3u32.to_le_bytes());
    data.extend(1u64.to_le_bytes());
    let main = shard != Some(1);
    let count = u64::from(main) * 5 + u64::from(shard.is_some()) * 3;
    data.extend(count.to_le_bytes());
    if main {
        for (k, v) in [
            ("general.architecture", arch),
            ("general.name", "Qwen4 Example"),
            (
                "tokenizer.chat_template",
                "reasoning_effort not in ('xhigh','medium','low')",
            ),
        ] {
            text(&mut data, k);
            data.extend(8u32.to_le_bytes());
            text(&mut data, v);
        }
        text(&mut data, "tokenizer.ggml.tokens");
        data.extend(9u32.to_le_bytes());
        data.extend(8u32.to_le_bytes());
        data.extend(2u64.to_le_bytes());
        text(&mut data, "一");
        text(&mut data, "//");
        text(&mut data, "general.file_type");
        data.extend(4u32.to_le_bytes());
        data.extend(ty.to_le_bytes());
    }
    if let Some(i) = shard {
        for (key, n) in [("split.no", i), ("split.count", 2), ("split.tensors.count", 2)] {
            text(&mut data, key);
            data.extend(2u32.to_le_bytes());
            data.extend(n.to_le_bytes());
        }
    }
    text(&mut data, role);
    data.extend(1u32.to_le_bytes());
    data.extend(1u64.to_le_bytes());
    data.extend(0u32.to_le_bytes());
    data.extend(0u64.to_le_bytes());
    data.resize(data.len().next_multiple_of(32) + 4, 0);
    data
}
fn parse(data: &[u8]) -> io::Result<Header> {
    metadata(header(data, MAX_HEADER, &|| false, |_| {})?.0)
}

fn header(
    source: &(impl Source + ?Sized),
    budget: u64,
    cancelled: &impl Fn() -> bool,
    progress: impl FnMut(u64),
) -> io::Result<(kv::Metadata, SplitSet)> {
    let mut set = SplitSet::default();
    let fields = split::header(source, budget, cancelled, progress, &mut set)?;
    Ok((fields, set))
}

/// Each physical read must extend the prefix in order, not revisit a field or
/// pull a buffer of weights after the declared index budget is exhausted.
struct Meter<'a> {
    data: &'a [u8],
    end: std::cell::Cell<u64>,
}

impl Source for Meter<'_> {
    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> Result<(), crate::format::Error> {
        assert_eq!(offset, self.end.get());
        self.end.set(offset + dst.len() as u64);
        self.data.read_exact_at(offset, dst)
    }
}

#[test]
fn fixed_rejection_and_index_limits_precede_prefetch() {
    let role = "blk.0.norm.weight";
    let mut data = sample("qwen35", 41, role, None);
    let name = data.windows(role.len()).position(|s| s == role.as_bytes()).unwrap();
    let end = (name + role.len() + 4 + 8 + 4 + 8) as u64; // rank, dimension, type, offset
    data.resize(128 * 1024, 0);
    let metered = Meter {
        data: &data,
        end: Default::default(),
    };
    for (budget, bytes) in [(23, 0), (24, 24), (end - 1, end - 1), (end, end)] {
        metered.end.set(0);
        let result = header(&metered, budget, &|| false, |_| {});
        assert_eq!(result.is_ok(), budget == end);
        assert_eq!(metered.end.get(), bytes);
    }
    // The scan may prefetch beyond the directory; its *reported* size may not.
    assert_eq!(
        header(&data[..], MAX_HEADER, &|| false, |_| {})
            .unwrap()
            .1
            .index_bytes(),
        end
    );
    data[4] = 2;
    let invalid = Meter {
        data: &data,
        end: Default::default(),
    };
    assert_eq!(
        header(&invalid, MAX_HEADER, &|| false, |_| {}).err().unwrap().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(invalid.end.get(), 24);
}

#[test]
fn cancellation_during_a_buffer_refill_is_not_retried_by_read_exact() {
    let mut data = sample("qwen35", 41, "blk.0.norm.weight", None);
    data.truncate(16);
    data.extend(1u64.to_le_bytes());
    text(&mut data, "tokenizer.chat_template");
    data.extend(8u32.to_le_bytes());
    text(&mut data, &"x".repeat(160 * 1024));
    let metered = Meter {
        data: &data,
        end: Default::default(),
    };
    let stop = std::cell::Cell::new(false);
    let err = header(&metered, MAX_HEADER, &|| stop.replace(false), |_| stop.set(true))
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert_eq!(metered.end.get(), 24 + 64 * 1024);
}

#[test]
fn header_uses_metadata_not_filename_and_skips_variable_length_arrays() {
    let data = sample("qwen4exp", 15, "blk.0.norm.weight", None);
    let (fields, directory) = header(&data[..], MAX_HEADER, &|| false, |_| {}).unwrap();
    let m = metadata(fields)
        .unwrap()
        .model(Path::new("bad-name.Q8_0.gguf"), &directory)
        .unwrap();
    assert_eq!(m.name, "Qwen4 Example");
    assert_eq!(m.quantization, "Q4_K_M");
    assert_eq!(m.default_effort, "xhigh");
    assert!(m.efforts.contains(&"medium"));
    for i in 0..data.len() - 35 {
        assert!(parse(&data[..i]).is_err());
    }
    let mut bad = data;
    bad[24..32].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(parse(&bad).is_err());
}
fn with_metadata(fields: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut data = sample("qwen35", 41, "blk.0.norm.weight", None);
    let mut extra = Vec::new();
    for &(key, ty, value) in fields {
        text(&mut extra, key);
        extra.extend(ty.to_le_bytes());
        extra.extend(value);
    }
    data[16..24].copy_from_slice(&(5 + fields.len() as u64).to_le_bytes());
    data.splice(24..24, extra);
    data.extend([0; 32]);
    data
}

#[test]
fn duplicate_keys_and_mistyped_metadata_cannot_change_picker_results() {
    let with_extra = |fields: &[(&str, u32, &[u8])]| parse(&with_metadata(fields));
    let good = with_extra(&[("qwen35.context_length", 10, &u64::from(u32::MAX).to_le_bytes())]).unwrap();
    assert_eq!(good.context, Some(u32::MAX));
    for (key, ty, value) in [
        ("general.name", 8, &[0; 8][..]),
        ("general.type", 0, &[1]),
        ("qwen35.context_length", 5, &(-1_i32).to_le_bytes()),
        ("qwen35.context_length", 10, &(1_u64 << 32).to_le_bytes()),
        ("qwen35.context_length", 6, &1.0_f32.to_le_bytes()),
        ("tokenizer.ggml.pre", 7, &[0]),
        ("tokenizer.ggml.merges", 9, &[5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        ("unknown", 7, &[2]),
        ("unknown", 13, &[]),
    ] {
        let err = with_extra(&[(key, ty, value)]).err().expect(key);
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{key}: {ty}");
    }
    assert!(with_extra(&[("unknown", 0, &[1][..]); 2]).is_err());
}

#[test]
fn tokenizer_payloads_are_independent_lazy_first_shard_streams() {
    use std::io::Read;
    let base = std::env::temp_dir().join(format!("fiatlux-vocab-{}", std::process::id()));
    fs::create_dir_all(&base).unwrap();
    let mut merges = 8_u32.to_le_bytes().to_vec();
    merges.extend(2_u64.to_le_bytes());
    text(&mut merges, "");
    text(&mut merges, &"x".repeat(BUFFER_BYTES + 1));
    let mut types = 5_u32.to_le_bytes().to_vec();
    types.extend(1_u64.to_le_bytes());
    types.extend((-2_i32).to_le_bytes());
    let mut data = with_metadata(&[
        ("tokenizer.ggml.merges", 9, &merges),
        ("tokenizer.ggml.token_type", 9, &types),
        ("qwen35.context_length", 4, &2048_u32.to_le_bytes()),
        ("qwen4exp.context_length", 4, &1024_u32.to_le_bytes()),
    ]);
    let i = data.windows(3).position(|s| s == "一".as_bytes()).unwrap();
    data[i..i + 3].copy_from_slice(&[0xff, 0, 0xfe]);
    fs::write(base.join("vocab.gguf"), data).unwrap();
    // An edge-triggered cancellation during discovery must not get
    // swallowed as an ineligible file, even if the next poll is false.
    let poll = std::cell::Cell::new(0);
    let err = scan(&base, || {
        poll.set(poll.get() + 1);
        poll.get() == 2
    })
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    let model = scan(&base, || false).unwrap().models.remove(0);
    assert_eq!(model.context, Some(2048));
    {
        let loaded = load(&model, || false, |_| {}).unwrap();
        assert!(loaded.tokenizer_array(TokenizerArray::Scores).is_none());
        let (count, mut first) = loaded.tokenizer_array(TokenizerArray::Tokens).unwrap();
        assert_eq!(count, 2);
        assert_eq!(u64le(&mut first).unwrap(), 3);
        let (count, mut second) = loaded.tokenizer_array(TokenizerArray::Merges).unwrap();
        assert_eq!(count, 2);
        let mut all = Vec::new();
        second.read_to_end(&mut all).unwrap();
        assert_eq!(all, merges[12..]);
        let mut token = [0; 3];
        first.read_exact(&mut token).unwrap();
        assert_eq!(token, [255, 0, 254]);
        assert_eq!(u64le(&mut first).unwrap(), 2);
        let mut last = Vec::new();
        first.read_to_end(&mut last).unwrap();
        assert_eq!(last, b"//");
        let (count, mut ty) = loaded.tokenizer_array(TokenizerArray::TokenType).unwrap();
        assert_eq!(count, 1);
        assert_eq!(u32le(&mut ty).unwrap(), (-2_i32) as u32);
        assert_eq!(ty.read(&mut token).unwrap(), 0);
    }
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn only_supported_trunks_with_complete_splits_are_advertised() {
    let base = std::env::temp_dir().join(format!("fiatlux-scan-{}", std::process::id()));
    let dir = base.join("nested");
    fs::create_dir_all(&dir).unwrap();
    let main = "blk.0.attn_qkv.weight";
    for (name, arch, ty, role) in [
        ("mmproj.gguf", "clip", 32, main),
        ("ptq.gguf", "qwen35", 143, main),
        ("mtp.gguf", "qwen4exp", 2, "blk.48.nextn.weight"),
        ("old.gguf", "qwen2", 15, main),
    ] {
        fs::write(dir.join(name), sample(arch, ty, role, None)).unwrap();
    }
    fs::write(
        dir.join("A.B-00001-of-00002.gguf"),
        sample("qwen4exp", 15, main, Some(0)),
    )
    .unwrap();
    let second = dir.join("A.B-00002-of-00002.gguf");
    assert!(scan(&base, || false).unwrap().models.is_empty());
    fs::write(&second, sample("", 0, "per_layer_token_embd.weight", Some(1))).unwrap();
    fs::write(base.join("B.GGUF"), sample("qwen35", 41, main, None)).unwrap();
    assert_eq!(
        scan(&base, || false)
            .unwrap()
            .models
            .iter()
            .map(|m| m.quantization)
            .collect::<Vec<_>>(),
        ["Q2_0", "Q4_K_M"]
    );
    let m = scan(&base, || false).unwrap().models.remove(1);
    let mut steps = Vec::new();
    let loaded = load(&m, || false, |pct| steps.push(pct)).unwrap();
    assert!(steps.windows(2).all(|p| p[0] <= p[1]));
    assert_eq!((steps[0], steps.last()), (0, Some(&100)));
    let mut word = [255; 4];
    loaded.read_at("per_layer_token_embd.weight", 0, &mut word).unwrap();
    assert_eq!(word, [0; 4]);
    assert!(loaded.read_at("per_layer_token_embd.weight", 1, &mut word).is_err());
    assert!(loaded.read_at(main, u64::MAX, &mut word).is_err());
    assert!(fs::remove_file(&second).is_err());
    drop(loaded);
    let stop = std::cell::Cell::new(false);
    assert_eq!(
        load(&m, || stop.get(), |pct| stop.set(pct > 0)).unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    fs::remove_file(&second).unwrap();
    assert!(load(&m, || false, |_| {}).is_err());
    assert_eq!(scan(&base, || true).unwrap_err().kind(), io::ErrorKind::Interrupted);
    fs::remove_dir_all(&base).unwrap();
}
#[test]
#[ignore = "requires an explicit FIATLUX_TEST_DIR containing the three target models"]
fn inspect_local_examples() {
    let root = std::env::var_os("FIATLUX_TEST_DIR").unwrap();
    let catalog = scan(Path::new(&root), || false).unwrap();
    assert!(catalog.models.iter().any(|m| m.name.starts_with("Qwen3.8-Flash-Next")
        && m.quantization == "Q2_0"
        && m.efforts.contains(&"medium")
        && !m.efforts.contains(&"high")));
    for m in &catalog.models {
        let start = std::time::Instant::now();
        let loaded = load(m, || false, |_| {}).unwrap();
        assert_eq!(loaded.model(), m);
        println!("{} · {} {:?} {:?}", m.name, m.quantization, m.efforts, start.elapsed());
    }
    assert!(
        catalog
            .models
            .iter()
            .any(|m| m.quantization == "Q4_K_M" && m.name == "Qwen4-35B-A3B" && m.efforts.contains(&"high"))
    );
    assert!(
        catalog
            .models
            .iter()
            .any(|m| m.quantization == "Q2_0" && m.name.starts_with("Ternary-Bonsai") && m.efforts.contains(&"medium"))
    );
    assert!(
        !catalog
            .models
            .iter()
            .any(|m| m.path.file_name().unwrap().to_string_lossy().starts_with("mtp-"))
    );
}

#[path = "catalog_split_tests.rs"]
mod splits;
