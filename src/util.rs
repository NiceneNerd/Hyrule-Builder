use anyhow::{Context, Result, format_err};
pub use botw_utils::extensions::{AAMP_EXTS, BYML_EXTS};
use join_str::jstr;
use path_slash::PathExt;
use roead::{aamp::ParameterIO, byml::Byml};
use std::path::Path;
use std::sync::LazyLock;

pub static PROCESSED_DIRS: &[&str] = &["Actor", "Event", "Map", "Pack"];

pub static UNPROCESSED_DIRS: &[&str] = &[
    "Effect",
    "Font",
    "Game",
    "Layout",
    "Local",
    "Model",
    "Movie",
    "NavMesh",
    "Physics",
    "Sound",
    "Terrain",
    "StockItem",
    "System",
    "Voice",
    "UI",
];

pub static EXCLUDE_RSTB: &[&str] = &[
    "pack", "bgdata", "txt", "bgsvdata", "yml", "json", "ps1", "bak", "bat", "ini", "png", "bfstm",
    "py", "sh", "old", "stera",
];

pub static SARC_EXTS: LazyLock<Vec<Option<&'static std::ffi::OsStr>>> = LazyLock::new(|| {
    botw_utils::extensions::SARC_EXTS
        .iter()
        .map(|ext| Some(std::ffi::OsStr::new(ext)))
        .collect()
});

pub fn get_ext(file: &Path) -> Result<&str> {
    file.extension()
        .ok_or_else(|| format_err!("No extension on {:?}", &file))?
        .to_str()
        .context("Invalid UTF 8 in file extension")
}

fn relax_yaml_flow(text: &str) -> String {
    let mut output = String::with_capacity(text.len() + 16);
    let mut flow_depth = 0usize;
    let mut quote = None;
    for line in text.split_inclusive('\n') {
        let body = line.strip_suffix('\n').unwrap_or(line);
        if flow_depth > 0
            && !body.is_empty()
            && !body.starts_with(char::is_whitespace)
            && !body.starts_with('#')
        {
            output.push_str("  ");
        }
        output.push_str(body);
        if !body.is_empty() {
            output.push('\n');
        }
        let mut escaped = false;
        for ch in body.chars() {
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                } else if ch == '\\' && q == '"' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
                continue;
            }
            match ch {
                '\'' | '"' => quote = Some(ch),
                '#' => break,
                '{' | '[' => flow_depth += 1,
                '}' | ']' => flow_depth = flow_depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    output
}

fn repair_yaml_flow_missing_commas(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut output = String::with_capacity(text.len() + 16);
    let mut quote = None;
    let mut escaped = false;
    let mut flow_stack: Vec<char> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = quote {
            output.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' && q == '"' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            output.push(ch);
            i += 1;
            continue;
        }
        if ch == '{' || ch == '[' {
            flow_stack.push(ch);
            output.push(ch);
            i += 1;
            continue;
        }
        if ch == '}' || ch == ']' {
            if flow_stack.last().copied() == Some(if ch == '}' { '{' } else { '[' }) {
                flow_stack.pop();
            }
            output.push(ch);
            i += 1;
            continue;
        }
        if ch.is_whitespace()
            && flow_stack.last() == Some(&'{')
            && let Some(last) = output.chars().rev().find(|c| !c.is_whitespace())
            && !matches!(last, '{' | ',' | ':' | '[')
        {
            let mut j = i;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            let mut k = j;
            if k < chars.len() && (chars[k].is_alphanumeric() || chars[k] == '_' || chars[k] == '-')
            {
                k += 1;
                while k < chars.len()
                    && (chars[k].is_alphanumeric() || matches!(chars[k], '_' | '-' | '.'))
                {
                    k += 1;
                }
                while k < chars.len() && chars[k].is_whitespace() {
                    k += 1;
                }
                if k < chars.len()
                    && chars[k] == ':'
                    && k + 1 < chars.len()
                    && (chars[k + 1].is_whitespace() || matches!(chars[k + 1], ',' | '}' | ']'))
                {
                    output.push(',');
                }
            }
        }
        output.push(ch);
        i += 1;
    }
    output
}

pub fn parse_byml(text: &str) -> Result<Byml> {
    if let Ok(v) = Byml::from_text(text) {
        return Ok(v);
    }
    // Only retry with a repair if it actually changed the text; re-parsing an
    // identical string is guaranteed to fail again.
    let relaxed = relax_yaml_flow(text);
    if relaxed != text {
        if let Ok(v) = Byml::from_text(&relaxed) {
            return Ok(v);
        }
    }
    let repaired = repair_yaml_flow_missing_commas(text);
    if repaired != text {
        if let Ok(v) = Byml::from_text(&repaired) {
            return Ok(v);
        }
        if relaxed != text {
            if let Ok(v) = Byml::from_text(&relax_yaml_flow(&repaired)) {
                return Ok(v);
            }
        }
    }
    Err(Byml::from_text(text).unwrap_err().into())
}

pub fn parse_aamp_text(text: &str) -> Result<ParameterIO> {
    if let Ok(v) = ParameterIO::from_text(text) {
        return Ok(v);
    }
    let relaxed = relax_yaml_flow(text);
    if relaxed != text {
        if let Ok(v) = ParameterIO::from_text(&relaxed) {
            return Ok(v);
        }
    }
    let repaired = repair_yaml_flow_missing_commas(text);
    if repaired != text {
        if let Ok(v) = ParameterIO::from_text(&repaired) {
            return Ok(v);
        }
        if relaxed != text {
            if let Ok(v) = ParameterIO::from_text(&relax_yaml_flow(&repaired)) {
                return Ok(v);
            }
        }
    }
    Err(ParameterIO::from_text(text).unwrap_err().into())
}

fn parse_msyt_once(text: &str) -> Result<msyt::Msyt> {
    let options = serde_ryml::ReadOptions::serde_yaml();
    serde_ryml::from_str_with(text, options).or_else(|e| {
        #[derive(serde::Deserialize)]
        struct LegacyMsyt(#[serde(with = "serde_ryml::with::singleton_map_recursive")] msyt::Msyt);
        serde_ryml::from_str_with::<LegacyMsyt>(text, options)
            .map(|legacy| legacy.0)
            .context(e)
    })
}

/// Serialize MSYT in the classic singleton-map YAML form (`- text: ...`).
/// The `!tag` form is not round-trippable: controls nesting tagged enums
/// (e.g. `icon: !x 12`) fail to parse back under serde's internally tagged
/// enum rules, while the map form parses through the primary path.
pub fn msyt_to_yaml(msyt: &msyt::Msyt) -> Result<String> {
    #[derive(serde::Serialize)]
    struct MapForm<'a>(#[serde(with = "serde_ryml::with::singleton_map_recursive")] &'a msyt::Msyt);
    Ok(serde_ryml::to_string_with(
        &MapForm(msyt),
        serde_ryml::WriteOptions::serde_yaml(),
    )?)
}

fn normalize_legacy_msyt_controls(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut output: Vec<String> = Vec::with_capacity(lines.len() + 8);
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        output.push(line.to_owned());
        if line.trim() == "kind: raw" {
            let kind_indent = line.len() - line.trim_start().len();
            let mut j = i + 1;
            while j < lines.len() && lines[j].trim().is_empty() {
                j += 1;
            }
            if j < lines.len() {
                let group = lines[j];
                let group_indent = group.len() - group.trim_start().len();
                if group_indent >= kind_indent
                    && let Some((key, _)) = group.trim_start().split_once(':')
                {
                    output.push(format!("{}type: {}", " ".repeat(group_indent), key));
                    let mut k = j + 1;
                    let dedent = if k < lines.len() && !lines[k].trim().is_empty() {
                        (lines[k].len() - lines[k].trim_start().len()).saturating_sub(group_indent)
                    } else {
                        0
                    };
                    while k < lines.len() {
                        let child = lines[k];
                        let child_indent = child.len() - child.trim_start().len();
                        if !child.trim().is_empty() && child_indent <= group_indent {
                            break;
                        }
                        if child.trim().is_empty() {
                            output.push(String::new());
                        } else {
                            let cut = dedent.min(child_indent - group_indent);
                            output.push(format!(
                                "{}{}",
                                " ".repeat(child_indent - cut),
                                child.trim_start()
                            ));
                        }
                        k += 1;
                    }
                    i = k;
                    continue;
                }
            }
        }
        i += 1;
    }
    output.join("\n")
}

fn finalize_msyt(mut msyt: msyt::Msyt) -> msyt::Msyt {
    if msyt.msbt.atr1_unknown.is_some_and(|size| size != 4)
        && msyt
            .entries
            .values()
            .any(|entry| entry.attributes.is_some())
    {
        msyt.msbt.atr1_unknown = Some(4);
    }
    msyt
}

pub fn parse_msyt(text: &str) -> Result<msyt::Msyt> {
    parse_msyt_once(text)
        .map(finalize_msyt)
        .or_else(|_| parse_msyt_once(&normalize_legacy_msyt_controls(text)).map(finalize_msyt))
}

fn rd_u16(data: &[u8], p: usize, big: bool) -> u16 {
    let b = [data[p], data[p + 1]];
    if big {
        u16::from_be_bytes(b)
    } else {
        u16::from_le_bytes(b)
    }
}

fn rd_u32(data: &[u8], p: usize, big: bool) -> u32 {
    let b: [u8; 4] = data[p..p + 4].try_into().unwrap();
    if big {
        u32::from_be_bytes(b)
    } else {
        u32::from_le_bytes(b)
    }
}

/// Old Hyrule Builder artifacts wrote the ATR1 section with `attribute_size`
/// 0 even when a string pool was present, which msbt-rs rejects (string
/// attributes must be size 4). Patch the field to 4 and retry. Original game
/// files are unaffected: their ATR1 sections are either empty (which parses
/// fine already) or already size 4.
fn patch_atr1_attribute_size(data: &mut [u8]) -> bool {
    const HEADER: usize = 0x20;
    if data.len() < HEADER || &data[..8] != b"MsgStdBn" {
        return false;
    }
    let big = match [data[8], data[9]] {
        [0xFE, 0xFF] => true,
        [0xFF, 0xFE] => false,
        _ => return false,
    };
    let sections = rd_u16(data, 14, big) as usize;
    let mut pos = HEADER;
    for _ in 0..sections {
        if pos + 16 > data.len() {
            return false;
        }
        let size = rd_u32(data, pos + 4, big) as usize;
        if &data[pos..pos + 4] == b"ATR1" {
            if size < 8 {
                return false;
            }
            // Section body: entry_count u32, then attribute_size u32.
            let field = pos + 16 + 4;
            if rd_u32(data, field, big) == 0 {
                let bytes = if big {
                    4u32.to_be_bytes()
                } else {
                    4u32.to_le_bytes()
                };
                data[field..field + 4].copy_from_slice(&bytes);
                return true;
            }
            return false;
        }
        pos = (pos + 16 + size + 15) & !15;
    }
    false
}

/// Parse MSBT bytes, falling back to an ATR1 attribute-size repair for old
/// build artifacts.
pub fn parse_msbt_bytes(data: &[u8]) -> Result<msyt::Msyt> {
    match msyt::Msyt::from_msbt_bytes(data) {
        Ok(m) => Ok(m),
        Err(e) => {
            let mut patched = data.to_vec();
            if patch_atr1_attribute_size(&mut patched) {
                msyt::Msyt::from_msbt_bytes(&patched).map_err(|_| e)
            } else {
                Err(e)
            }
        }
    }
}

pub fn parse_aamp(file: &Path) -> Result<ParameterIO> {
    if file.extension() == Some(std::ffi::OsStr::new("yml")) {
        parse_aamp_text(&std::fs::read_to_string(file)?)
            .with_context(|| jstr!("Failed to parse AAMP file {&file.to_slash_lossy()}"))
    } else {
        Ok(ParameterIO::from_binary(std::fs::read(file)?)
            .with_context(|| jstr!("Failed to parse AAMP file {&file.to_slash_lossy()}"))?)
    }
}

#[inline]
pub fn validate_source(source: &Path) -> bool {
    source.join("content").exists()
        || source.join("aoc").exists()
        || source.join("01007EF00011E000/romfs").exists()
        || source.join("01007EF00011F001/romfs").exists()
}
