//! Streaming GGUF v2/v3 binary KV metadata parser and validator.
//!
//! Qwen3.5's 248k-token vocabulary places `tokenizer.chat_template` ~16 MiB
//! deep inside the KV metadata section. This parser reads only the keys it
//! needs and skips large non-target arrays/strings via `Seek::seek` so
//! inspection completes in under a millisecond with minimal allocations.

use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;

pub const GGUF_MAGIC: &[u8; 4] = b"GGUF";
pub const GGUF_FILE_TYPE_MOSTLY_Q4_K_M: u32 = 15;

const MAX_KV_COUNT: u64 = 1_000_000;
const MAX_KEY_BYTES: u64 = 4 * 1024;
const MAX_TARGET_VALUE_BYTES: u64 = 1024 * 1024; // 1 MiB cap for chat_template
const MAX_SMALL_STRING_BYTES: u64 = 16 * 1024;

// GGUF metadata value type tags
const TYPE_UINT8: u32 = 0;
const TYPE_INT8: u32 = 1;
const TYPE_UINT16: u32 = 2;
const TYPE_INT16: u32 = 3;
const TYPE_UINT32: u32 = 4;
const TYPE_INT32: u32 = 5;
const TYPE_FLOAT32: u32 = 6;
const TYPE_BOOL: u32 = 7;
const TYPE_STRING: u32 = 8;
const TYPE_ARRAY: u32 = 9;
const TYPE_UINT64: u32 = 10;
const TYPE_INT64: u32 = 11;
const TYPE_FLOAT64: u32 = 12;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GgufMetadata {
    pub version: u32,
    pub tensor_count: u64,
    pub kv_count: u64,
    pub architecture: Option<String>,
    pub name: Option<String>,
    pub file_type: Option<u32>,
    pub quantization_label: Option<String>,
    pub tokenizer_model: Option<String>,
    pub chat_template: Option<String>,
    pub context_length: Option<u64>,
    pub is_projector: bool,
}

impl GgufMetadata {
    pub fn has_chat_template(&self) -> bool {
        self.chat_template
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty())
    }
}

pub fn file_type_to_quant_label(file_type: u32) -> Option<&'static str> {
    match file_type {
        0 => Some("F32"),
        1 => Some("F16"),
        2 => Some("Q4_0"),
        3 => Some("Q4_1"),
        7 => Some("Q8_0"),
        8 => Some("Q5_0"),
        9 => Some("Q5_1"),
        10 => Some("Q2_K"),
        11 => Some("Q3_K_S"),
        12 => Some("Q3_K_M"),
        13 => Some("Q3_K_L"),
        14 => Some("Q4_K_S"),
        15 => Some("Q4_K_M"),
        16 => Some("Q5_K_S"),
        17 => Some("Q5_K_M"),
        18 => Some("Q6_K"),
        _ => None,
    }
}

pub fn inspect_gguf_file(path: &Path) -> Result<GgufMetadata> {
    let file =
        File::open(path).with_context(|| format!("无法打开 GGUF 文件：{}", path.display()))?;
    let file_len = file
        .metadata()
        .with_context(|| format!("无法读取 GGUF 文件元数据：{}", path.display()))?
        .len();
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    inspect_gguf_reader(&mut reader, file_len)
}

pub fn inspect_gguf_reader<R: Read + Seek>(reader: &mut R, total_len: u64) -> Result<GgufMetadata> {
    let mut magic = [0u8; 4];
    reader
        .read_exact(&mut magic)
        .context("GGUF 文件头过短，缺少魔数")?;
    ensure!(&magic == GGUF_MAGIC, "不是有效的 GGUF 文件（魔数不匹配）");

    let version = read_u32(reader).context("读取 GGUF 版本失败")?;
    ensure!(
        version == 2 || version == 3,
        "不支持的 GGUF 版本：{version}（仅支持 v2/v3）"
    );

    let tensor_count = read_u64(reader).context("读取 GGUF tensor_count 失败")?;
    let kv_count = read_u64(reader).context("读取 GGUF metadata_kv_count 失败")?;
    ensure!(
        kv_count <= MAX_KV_COUNT,
        "GGUF metadata_kv_count 异常过大：{kv_count}"
    );

    let mut meta = GgufMetadata {
        version,
        tensor_count,
        kv_count,
        architecture: None,
        name: None,
        file_type: None,
        quantization_label: None,
        tokenizer_model: None,
        chat_template: None,
        context_length: None,
        is_projector: false,
    };

    for idx in 0..kv_count {
        let key_len = read_u64(reader).with_context(|| format!("读取 KV[{idx}] 键长失败"))?;
        ensure!(
            key_len <= MAX_KEY_BYTES,
            "GGUF KV[{idx}] 键名过长：{key_len}"
        );
        let key = read_string_exact(reader, key_len)
            .with_context(|| format!("读取 KV[{idx}] 键名失败"))?;
        let val_type =
            read_u32(reader).with_context(|| format!("读取 KV[{idx}] ({key}) 类型失败"))?;

        if key == "general.architecture" && val_type == TYPE_STRING {
            let arch = read_gguf_string_bounded(reader, MAX_SMALL_STRING_BYTES)?;
            if arch.eq_ignore_ascii_case("clip") || arch.to_ascii_lowercase().contains("mmproj") {
                meta.is_projector = true;
            }
            meta.architecture = Some(arch);
        } else if key == "general.name" && val_type == TYPE_STRING {
            meta.name = Some(read_gguf_string_bounded(reader, MAX_SMALL_STRING_BYTES)?);
        } else if key == "general.file_type" {
            meta.file_type = read_as_u32(reader, val_type, total_len)?;
        } else if key == "tokenizer.ggml.model" && val_type == TYPE_STRING {
            meta.tokenizer_model = Some(read_gguf_string_bounded(reader, MAX_SMALL_STRING_BYTES)?);
        } else if key == "tokenizer.chat_template" && val_type == TYPE_STRING {
            meta.chat_template = Some(read_gguf_string_bounded(reader, MAX_TARGET_VALUE_BYTES)?);
        } else if key.ends_with(".context_length") {
            let arch_matches = meta
                .architecture
                .as_deref()
                .is_some_and(|a| key == format!("{a}.context_length"));
            if arch_matches || key == "qwen35.context_length" || meta.context_length.is_none() {
                if let Some(ctx) = read_as_u64(reader, val_type, total_len)? {
                    meta.context_length = Some(ctx);
                }
            } else {
                skip_value(reader, val_type, total_len, 0)?;
            }
        } else if key == "clip.has_vision_encoder"
            || key == "clip.projector_type"
            || key.starts_with("mmproj.")
        {
            meta.is_projector = true;
            skip_value(reader, val_type, total_len, 0)?;
        } else {
            skip_value(reader, val_type, total_len, 0)?;
        }
    }

    if let Some(ft) = meta.file_type {
        meta.quantization_label = file_type_to_quant_label(ft).map(str::to_owned);
    }

    Ok(meta)
}

/// Validates that a GGUF file is a text-only Qwen3.5 model with the expected
/// quantization, tokenizer model, and chat template (rejecting `mmproj`/`clip`).
pub fn validate_qwen35_text_gguf(path: &Path, expected_quant: &str) -> Result<GgufMetadata> {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        let lower = name.to_ascii_lowercase();
        ensure!(
            !lower.contains("mmproj"),
            "拒绝视觉投影文件（mmproj）：{name}"
        );
    }

    let meta = inspect_gguf_file(path)?;

    ensure!(
        !meta.is_projector,
        "拒绝加载视觉投影模型（clip/mmproj），仅支持纯文本 GGUF"
    );

    let arch = meta
        .architecture
        .as_deref()
        .context("GGUF 缺少 general.architecture 元数据")?;
    ensure!(
        arch.eq_ignore_ascii_case("qwen35"),
        "GGUF 架构不匹配：期望 qwen35，实际为 {arch}"
    );

    let quant = meta
        .quantization_label
        .as_deref()
        .context("GGUF 缺少可识别的 general.file_type 量化信息")?;
    ensure!(
        quant.eq_ignore_ascii_case(expected_quant),
        "GGUF 量化不匹配：期望 {expected_quant}，实际为 {quant}"
    );

    let tok_model = meta
        .tokenizer_model
        .as_deref()
        .context("GGUF 缺少 tokenizer.ggml.model 元数据")?;
    ensure!(
        !tok_model.trim().is_empty(),
        "GGUF tokenizer.ggml.model 为空"
    );

    ensure!(
        meta.has_chat_template(),
        "GGUF 缺少 tokenizer.chat_template 元数据"
    );

    Ok(meta)
}

fn read_u32<R: Read>(r: &mut R) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64<R: Read>(r: &mut R) -> Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn read_string_exact<R: Read>(r: &mut R, len: u64) -> Result<String> {
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf)?;
    String::from_utf8(buf).context("GGUF 字符串不是有效的 UTF-8")
}

fn read_gguf_string_bounded<R: Read>(r: &mut R, max_len: u64) -> Result<String> {
    let len = read_u64(r)?;
    ensure!(
        len <= max_len,
        "GGUF 字符串超出读取上限（{len} > {max_len}）"
    );
    read_string_exact(r, len)
}

fn read_as_u32<R: Read + Seek>(r: &mut R, val_type: u32, total_len: u64) -> Result<Option<u32>> {
    match val_type {
        TYPE_UINT32 | TYPE_INT32 => {
            let mut b = [0u8; 4];
            r.read_exact(&mut b)?;
            Ok(Some(u32::from_le_bytes(b)))
        }
        TYPE_UINT64 | TYPE_INT64 => {
            let v = read_u64(r)?;
            Ok(u32::try_from(v).ok())
        }
        _ => {
            skip_value(r, val_type, total_len, 0)?;
            Ok(None)
        }
    }
}

fn read_as_u64<R: Read + Seek>(r: &mut R, val_type: u32, total_len: u64) -> Result<Option<u64>> {
    match val_type {
        TYPE_UINT32 => Ok(Some(u64::from(read_u32(r)?))),
        TYPE_INT32 => {
            let mut b = [0u8; 4];
            r.read_exact(&mut b)?;
            Ok(u64::try_from(i32::from_le_bytes(b)).ok())
        }
        TYPE_UINT64 => Ok(Some(read_u64(r)?)),
        TYPE_INT64 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)?;
            Ok(u64::try_from(i64::from_le_bytes(b)).ok())
        }
        _ => {
            skip_value(r, val_type, total_len, 0)?;
            Ok(None)
        }
    }
}

const fn fixed_scalar_size(val_type: u32) -> Option<u64> {
    match val_type {
        TYPE_UINT8 | TYPE_INT8 | TYPE_BOOL => Some(1),
        TYPE_UINT16 | TYPE_INT16 => Some(2),
        TYPE_UINT32 | TYPE_INT32 | TYPE_FLOAT32 => Some(4),
        TYPE_UINT64 | TYPE_INT64 | TYPE_FLOAT64 => Some(8),
        _ => None,
    }
}

fn skip_bytes_checked<R: Read + Seek>(r: &mut R, n: u64, total_len: u64) -> Result<()> {
    let pos = r.stream_position()?;
    let target = pos.checked_add(n).context("GGUF 偏移量溢出")?;
    ensure!(
        target <= total_len,
        "GGUF 元数据越界（{target} > {total_len}）"
    );
    let delta = i64::try_from(n).context("GGUF 跳过长度超出 i64 范围")?;
    r.seek(SeekFrom::Current(delta))?;
    Ok(())
}

fn skip_value<R: Read + Seek>(r: &mut R, val_type: u32, total_len: u64, depth: u32) -> Result<()> {
    ensure!(depth <= 8, "GGUF 数组嵌套深度超过限制");

    if let Some(size) = fixed_scalar_size(val_type) {
        return skip_bytes_checked(r, size, total_len);
    }

    match val_type {
        TYPE_STRING => {
            let len = read_u64(r)?;
            skip_bytes_checked(r, len, total_len)
        }
        TYPE_ARRAY => {
            let elem_type = read_u32(r)?;
            let count = read_u64(r)?;
            if let Some(elem_size) = fixed_scalar_size(elem_type) {
                let bytes = count
                    .checked_mul(elem_size)
                    .context("GGUF 数组字节长度溢出")?;
                return skip_bytes_checked(r, bytes, total_len);
            }
            for _ in 0..count {
                skip_value(r, elem_type, total_len, depth + 1)?;
            }
            Ok(())
        }
        other => bail!("未知 GGUF KV 值类型：{other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn push_str(buf: &mut Vec<u8>, s: &str) {
        buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
    }

    fn push_kv_str(buf: &mut Vec<u8>, k: &str, v: &str) {
        push_str(buf, k);
        buf.extend_from_slice(&TYPE_STRING.to_le_bytes());
        push_str(buf, v);
    }

    fn push_kv_u32(buf: &mut Vec<u8>, k: &str, v: u32) {
        push_str(buf, k);
        buf.extend_from_slice(&TYPE_UINT32.to_le_bytes());
        buf.extend_from_slice(&v.to_le_bytes());
    }

    fn push_kv_array_f32(buf: &mut Vec<u8>, k: &str, count: u64) {
        push_str(buf, k);
        buf.extend_from_slice(&TYPE_ARRAY.to_le_bytes());
        buf.extend_from_slice(&TYPE_FLOAT32.to_le_bytes());
        buf.extend_from_slice(&count.to_le_bytes());
        buf.resize(buf.len() + (count as usize) * 4, 0);
    }

    fn build_synthetic_gguf(arch: &str, file_type: u32, with_large_vocab: bool) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(GGUF_MAGIC);
        buf.extend_from_slice(&3u32.to_le_bytes()); // v3
        buf.extend_from_slice(&1u64.to_le_bytes()); // tensor_count
        let kv_count: u64 = if with_large_vocab { 7 } else { 5 };
        buf.extend_from_slice(&kv_count.to_le_bytes());

        push_kv_str(&mut buf, "general.architecture", arch);
        push_kv_u32(&mut buf, "general.file_type", file_type);
        push_kv_u32(&mut buf, &format!("{arch}.context_length"), 32768);
        push_kv_str(&mut buf, "tokenizer.ggml.model", "gpt2");

        if with_large_vocab {
            // Simulate a 248k-token string array (~16 MiB)
            let token_count = 248_000u64;
            let token = "tok_abcdef0123456789_xyz_0123456789_abcdef0123456789_123456"; // 57 bytes
            push_str(&mut buf, "tokenizer.ggml.tokens");
            buf.extend_from_slice(&TYPE_ARRAY.to_le_bytes());
            buf.extend_from_slice(&TYPE_STRING.to_le_bytes());
            buf.extend_from_slice(&token_count.to_le_bytes());
            for _ in 0..token_count {
                push_str(&mut buf, token);
            }
            push_kv_array_f32(&mut buf, "tokenizer.ggml.scores", token_count);
        }

        push_kv_str(
            &mut buf,
            "tokenizer.chat_template",
            "{% for m in messages %}{{ m.content }}{% endfor %}",
        );
        buf
    }

    #[test]
    fn parses_deep_chat_template_past_large_248k_vocab_fast() {
        let data = build_synthetic_gguf("qwen35", GGUF_FILE_TYPE_MOSTLY_Q4_K_M, true);
        assert!(
            data.len() > 15 * 1024 * 1024,
            "expected >15 MiB test payload"
        );

        let start = std::time::Instant::now();
        let mut cursor = Cursor::new(&data);
        let meta = inspect_gguf_reader(&mut cursor, data.len() as u64).unwrap();
        let elapsed = start.elapsed();

        assert_eq!(meta.version, 3);
        assert_eq!(meta.architecture.as_deref(), Some("qwen35"));
        assert_eq!(meta.file_type, Some(15));
        assert_eq!(meta.quantization_label.as_deref(), Some("Q4_K_M"));
        assert_eq!(meta.tokenizer_model.as_deref(), Some("gpt2"));
        assert_eq!(meta.context_length, Some(32768));
        assert!(meta.has_chat_template());
        assert!(!meta.is_projector);
        assert!(
            elapsed.as_millis() < 250,
            "streaming seek parser should be fast, took {elapsed:?}"
        );
    }

    #[test]
    fn rejects_clip_and_mmproj_and_wrong_quant() {
        let dir = std::env::temp_dir().join(format!(
            "typeriary-gguf-test-{}",
            hex::encode(typeriary_poc_privacy_gateway::vault::Vault::generate_key().as_ref())
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let good_path = dir.join("qwen3.5-9b-q4_k_m.gguf");
        std::fs::write(&good_path, build_synthetic_gguf("qwen35", 15, false)).unwrap();
        assert!(validate_qwen35_text_gguf(&good_path, "Q4_K_M").is_ok());

        let clip_path = dir.join("projector.gguf");
        std::fs::write(&clip_path, build_synthetic_gguf("clip", 1, false)).unwrap();
        let err = validate_qwen35_text_gguf(&clip_path, "Q4_K_M").unwrap_err();
        assert!(
            err.to_string().contains("视觉投影"),
            "unexpected err: {err}"
        );

        let mmproj_path = dir.join("mmproj-model-f16.gguf");
        std::fs::write(&mmproj_path, build_synthetic_gguf("qwen35", 15, false)).unwrap();
        assert!(validate_qwen35_text_gguf(&mmproj_path, "Q4_K_M").is_err());

        let wrong_quant = dir.join("qwen3.5-9b-q8_0.gguf");
        std::fs::write(&wrong_quant, build_synthetic_gguf("qwen35", 7, false)).unwrap();
        assert!(validate_qwen35_text_gguf(&wrong_quant, "Q4_K_M").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_magic_and_truncated_lengths() {
        let bad = b"NOTG\x03\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
        let mut cursor = Cursor::new(&bad[..]);
        assert!(inspect_gguf_reader(&mut cursor, bad.len() as u64).is_err());

        // Valid header claiming absurd array length beyond file end
        let mut evil = Vec::new();
        evil.extend_from_slice(GGUF_MAGIC);
        evil.extend_from_slice(&3u32.to_le_bytes());
        evil.extend_from_slice(&0u64.to_le_bytes());
        evil.extend_from_slice(&1u64.to_le_bytes());
        push_str(&mut evil, "tokenizer.ggml.scores");
        evil.extend_from_slice(&TYPE_ARRAY.to_le_bytes());
        evil.extend_from_slice(&TYPE_FLOAT32.to_le_bytes());
        evil.extend_from_slice(&u64::MAX.to_le_bytes());
        let mut c2 = Cursor::new(&evil);
        assert!(inspect_gguf_reader(&mut c2, evil.len() as u64).is_err());
    }
}
