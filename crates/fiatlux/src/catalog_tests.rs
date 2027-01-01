use super::*;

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
    let len = data.len() as u64;
    header(&mut data.take(len), len, &|| false, None)
}
#[test]
fn header_uses_metadata_not_filename_and_skips_variable_length_arrays() {
    let data = sample("qwen4exp", 15, "blk.0.norm.weight", None);
    let m = parse(&data)
        .unwrap()
        .model(Path::new("bad-name.Q8_0.gguf"), &BTreeMap::new())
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
