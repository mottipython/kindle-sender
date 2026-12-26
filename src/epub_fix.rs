use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use thiserror::Error;
use unicode_normalization::UnicodeNormalization;
use zip::write::SimpleFileOptions;
use zip::CompressionMethod;

pub const XHTML_EXT: &[&str] = &[".xhtml", ".html", ".htm", ".xht"];

#[derive(Error, Debug)]
pub enum EpubFixError {
    #[error("not a zip archive — is this really an epub? {0}")]
    NotAZip(String),
    #[error("corrupt entry in archive: {0}")]
    CorruptEntry(String),
    #[error("validation error: {0}")]
    ValidationError(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Zip error: {0}")]
    Zip(#[from] zip::result::ZipError),
}

/// Normalize posix paths inside zip archives (e.g. OEBPS/sub/../image.jpg -> OEBPS/image.jpg)
pub fn normalize_posix_path(path: &str) -> String {
    let mut parts = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        } else if part == ".." {
            parts.pop();
        } else {
            parts.push(part);
        }
    }
    parts.join("/")
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = ((bytes[i + 1] as char).to_digit(16), (bytes[i + 2] as char).to_digit(16)) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn unescape_xml_attr(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let num_re = Regex::new(r"&#(?:[xX]([0-9a-fA-F]+)|(\d+));").unwrap();
    let decoded_num = num_re.replace_all(s, |caps: &regex::Captures| {
        let code = if let Some(hex) = caps.get(1) {
            u32::from_str_radix(hex.as_str(), 16).ok()
        } else if let Some(dec) = caps.get(2) {
            dec.as_str().parse::<u32>().ok()
        } else {
            None
        };
        code.and_then(char::from_u32)
            .map(|c| c.to_string())
            .unwrap_or_else(|| caps[0].to_string())
    });
    decoded_num
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// A name as a reader that forgives case, slashes and accent forms would compare it.
fn archive_lookup_key(path: &str) -> String {
    normalize_posix_path(&path.replace('\\', "/"))
        .nfc()
        .flat_map(char::to_lowercase)
        .collect()
}

/// The link without its query and fragment.
fn plain_path(link: &str) -> &str {
    link.split(['?', '#']).next().unwrap_or(link)
}

fn epub_path_candidates(base_dir: &str, rel: &str) -> Vec<String> {
    let plain = unescape_xml_attr(rel);
    let mut out = Vec::new();
    for cand in [rel.to_string(), plain.clone(), percent_decode(&plain)] {
        let bare = plain_path(&cand).to_string();
        for variant in [cand, bare] {
            let joined = join_posix_path(base_dir, &variant.replace('\\', "/"));
            if !out.contains(&joined) {
                out.push(joined);
            }
        }
    }
    out
}

fn resolve_present(
    base_dir: &str,
    rel: &str,
    exact: &HashSet<String>,
    folded: &HashMap<String, String>,
) -> Option<String> {
    for cand in epub_path_candidates(base_dir, rel) {
        if exact.contains(&cand) {
            return Some(cand);
        }
        if let Some(real) = folded.get(&archive_lookup_key(&cand)) {
            return Some(real.clone());
        }
    }
    None
}
pub fn join_posix_path(base_dir: &str, relative: &str) -> String {
    if let Some(rest) = relative.strip_prefix('/') {
        normalize_posix_path(rest)
    } else if base_dir.is_empty() {
        normalize_posix_path(relative)
    } else {
        normalize_posix_path(&format!("{}/{}", base_dir, relative))
    }
}

/// Get directory component of a posix path
pub fn posix_dirname(path: &str) -> &str {
    match path.rfind('/') {
        Some(idx) => &path[..idx],
        None => "",
    }
}

/// Read all entries from an EPUB archive into memory.
/// Entry names in archive order, and every entry's bytes by name.
pub type EpubContents = (Vec<String>, HashMap<String, Vec<u8>>);

const MAX_UNPACKED_BYTES: usize = 1024 * 1024 * 1024;

/// Reads an entry, refusing to unpack more than `limit` bytes. The size in the header
/// isn't used: it can be wrong in a good book and is a lie in a zip bomb.
fn read_entry(entry: impl Read, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    entry.take(limit as u64 + 1).read_to_end(&mut data)?;
    if data.len() > limit {
        return Err(std::io::Error::other("the unpacked book is over the size limit"));
    }
    Ok(data)
}

pub fn read_all<P: AsRef<Path>>(path: P) -> Result<EpubContents, EpubFixError> {
    read_all_within(path, MAX_UNPACKED_BYTES)
}

/// `read_all` with its own limit on the unpacked size.
pub fn read_all_within<P: AsRef<Path>>(path: P, limit: usize) -> Result<EpubContents, EpubFixError> {
    let file = File::open(path.as_ref()).map_err(|e| EpubFixError::NotAZip(e.to_string()))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| EpubFixError::NotAZip(e.to_string()))?;

    let mut names = Vec::new();
    let mut files = HashMap::new();
    let mut left = limit;

    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| EpubFixError::CorruptEntry(e.to_string()))?;
        let name = entry.name().map(|n| n.into_owned()).unwrap_or_default();
        let data = read_entry(entry, left).map_err(|e| EpubFixError::CorruptEntry(format!("{}: {}", name, e)))?;
        left -= data.len();
        names.push(name.clone());
        files.insert(name, data);
    }

    Ok((names, files))
}

/// Whether the text starts with ASCII characters in UTF-16; `high` is the zero byte's place.
fn looks_like_utf16(data: &[u8], high: usize) -> bool {
    let even_or_odd = |start: usize| data.iter().skip(start).step_by(2).take(8);
    data.len() >= 6
        && even_or_odd(high).all(|&b| b == 0)
        && even_or_odd(1 - high).all(|b| b.is_ascii_graphic() || b.is_ascii_whitespace())
}

fn decode_declared_encoding(data: &[u8]) -> Option<&'static encoding_rs::Encoding> {
    let head = String::from_utf8_lossy(data);
    let xml_re = Regex::new(r#"(?i)^\s*<\?xml[^>]*\bencoding\s*=\s*["']([^"']+)["']"#).unwrap();
    let meta_re = Regex::new(r#"(?i)<meta\b[^>]*?\bcharset\s*=\s*["']?\s*([\w.:-]+)"#).unwrap();
    let label = xml_re
        .captures(&head)
        .and_then(|c| c.get(1))
        .or_else(|| meta_re.captures(&head).and_then(|c| c.get(1)))?
        .as_str()
        .trim();
    let enc = encoding_rs::Encoding::for_label(label.as_bytes())?;
    // ASCII-readable XML/meta labels cannot apply to UTF-16 byte streams.
    if enc == encoding_rs::UTF_16LE || enc == encoding_rs::UTF_16BE {
        return None;
    }
    Some(enc)
}

fn mostly_utf8_with_cp1252_stray(data: &[u8]) -> Option<String> {
    let mut out = String::with_capacity(data.len());
    let mut i = 0;
    let mut valid_non_ascii = 0usize;
    let mut stray_bytes = 0usize;

    while i < data.len() {
        match std::str::from_utf8(&data[i..]) {
            Ok(valid) => {
                valid_non_ascii += valid.chars().filter(|&c| c > '\x7f').count();
                out.push_str(valid);
                break;
            }
            Err(err) => {
                let good = &data[i..i + err.valid_up_to()];
                if let Ok(valid) = std::str::from_utf8(good) {
                    valid_non_ascii += valid.chars().filter(|&c| c > '\x7f').count();
                    out.push_str(valid);
                }
                i += err.valid_up_to();
                let bad_len = err.error_len().unwrap_or(1);
                for &b in &data[i..i + bad_len] {
                    stray_bytes += 1;
                    let one = [b];
                    let (ch, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(&one);
                    out.push_str(&ch);
                }
                i += bad_len;
            }
        }
    }

    if valid_non_ascii > stray_bytes {
        Some(out)
    } else {
        None
    }
}

/// Decode raw bytes to `(String, was_non_utf8)`:
/// 1) BOM, 2) BOMless UTF-16 pattern, 3) strict UTF-8,
/// 4) near-UTF-8 (if undeclared or declared UTF-8), 5) declared encoding, 6) cp1252.
fn decode_text_with_encoding(data: &[u8]) -> (String, bool) {
    if let Some((enc, bom_len)) = encoding_rs::Encoding::for_bom(data) {
        if enc == encoding_rs::UTF_16LE || enc == encoding_rs::UTF_16BE {
            let (cow, _) = enc.decode_without_bom_handling(&data[bom_len..]);
            return (cow.into_owned().trim_start_matches('\u{feff}').to_string(), true);
        }
    }
    if looks_like_utf16(data, 1) {
        let (cow, _) = encoding_rs::UTF_16LE.decode_without_bom_handling(data);
        return (cow.into_owned().trim_start_matches('\u{feff}').to_string(), true);
    }
    if looks_like_utf16(data, 0) {
        let (cow, _) = encoding_rs::UTF_16BE.decode_without_bom_handling(data);
        return (cow.into_owned().trim_start_matches('\u{feff}').to_string(), true);
    }

    let stripped = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data);
    if let Ok(s) = std::str::from_utf8(stripped) {
        return (s.trim_start_matches('\u{feff}').to_string(), false);
    }

    let declared = decode_declared_encoding(stripped);
    if declared.is_none() || declared == Some(encoding_rs::UTF_8) {
        if let Some(recovered) = mostly_utf8_with_cp1252_stray(stripped) {
            return (recovered.trim_start_matches('\u{feff}').to_string(), true);
        }
    }

    if let Some(enc) = declared {
        if enc != encoding_rs::UTF_8 {
            let (cow, _) = enc.decode_without_bom_handling(stripped);
            return (cow.into_owned().trim_start_matches('\u{feff}').to_string(), true);
        }
    }

    let (cow, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(stripped);
    (cow.into_owned().trim_start_matches('\u{feff}').to_string(), true)
}

/// Normalizes any XML declaration encoding to `utf-8` and returns UTF-8 bytes without BOM.
pub fn encode_xml_utf8(text: &str) -> Vec<u8> {
    let text = text.trim_start_matches('\u{feff}');
    let xml_decl_re = Regex::new(r"(?i)^\s*<\?xml[^>]*\?>").unwrap();
    let encoding_re = Regex::new(r#"(?i)encoding\s*=\s*["'][^"']*["']"#).unwrap();
    if let Some(mat) = xml_decl_re.find(text) {
        let decl = mat.as_str();
        if encoding_re.is_match(decl) {
            let fixed = encoding_re.replace(decl, r#"encoding="utf-8""#);
            return format!("{}{}", fixed, &text[mat.end()..]).into_bytes();
        }
    }
    text.as_bytes().to_vec()
}

/// Decode raw bytes to String (BOM, UTF-16, strict UTF-8, declared encoding, or cp1252).
pub fn decode_text(data: &[u8]) -> String {
    decode_text_with_encoding(data).0
}

/// Locate OPF path from container.xml, or fallback to scanning for .opf
pub fn find_opf_path(files: &HashMap<String, Vec<u8>>) -> Option<String> {
    if let Some(container_data) = files.get("META-INF/container.xml") {
        let text = decode_text(container_data);
        let re = Regex::new(r#"full-path\s*=\s*["']([^"']+)["']"#).unwrap();
        if let Some(caps) = re.captures(&text) {
            return Some(caps.get(1).unwrap().as_str().to_string());
        }
    }
    for name in files.keys() {
        if name.to_lowercase().ends_with(".opf") {
            return Some(name.clone());
        }
    }
    None
}

/// Fix 1: XML declaration and encoding
pub fn fix_encoding(files: &mut HashMap<String, Vec<u8>>, changes: &mut Vec<String>) {
    let xml_decl_re = Regex::new(r"(?i)^\s*<\?xml[^>]*\?>").unwrap();
    let encoding_re = Regex::new(r#"(?i)encoding\s*=\s*["'][^"']*["']"#).unwrap();

    let names: Vec<String> = files.keys().cloned().collect();
    for name in names {
        let lower = name.to_lowercase();
        if !XHTML_EXT.iter().any(|ext| lower.ends_with(ext)) {
            continue;
        }

        let (raw_text, non_utf8) = decode_text_with_encoding(&files[&name]);
        let text = raw_text.strip_prefix('\u{feff}').unwrap_or(&raw_text);
        if let Some(mat) = xml_decl_re.find(text) {
            let decl = mat.as_str();
            if !encoding_re.is_match(decl) {
                let trimmed = decl.trim_end();
                let without_end = trimmed.strip_suffix("?>").map_or(trimmed, str::trim_end);
                let fixed_decl = format!(r#"{} encoding="utf-8"?>"#, without_end);
                let new_text = format!("{}{}", fixed_decl, &text[mat.end()..]);
                files.insert(name.clone(), new_text.into_bytes());
                changes.push(format!("encoding: added utf-8 to declaration in {}", name));
            } else if non_utf8 {
                let fixed_decl = encoding_re.replace(decl, r#"encoding="utf-8""#);
                let new_text = format!("{}{}", fixed_decl, &text[mat.end()..]);
                files.insert(name.clone(), new_text.into_bytes());
                changes.push(format!("encoding: converted to utf-8 in {}", name));
            } else if let Some(enc_cap) = encoding_re.find(decl) {
                if !enc_cap.as_str().to_ascii_lowercase().contains("utf-8") {
                    let fixed_decl = encoding_re.replace(decl, r#"encoding="utf-8""#);
                    let new_text = format!("{}{}", fixed_decl, &text[mat.end()..]);
                    files.insert(name.clone(), new_text.into_bytes());
                    changes.push(format!("encoding: normalized declaration to utf-8 in {}", name));
                }
            }
        } else {
            let new_text = format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n{}", text);
            files.insert(name.clone(), new_text.into_bytes());
            changes.push(format!("encoding: added XML declaration to {}", name));
        }
    }
}

/// Fix 2: Language code in OPF
pub fn fix_language(files: &mut HashMap<String, Vec<u8>>, changes: &mut Vec<String>, default_lang: &str) {
    let opf_path = match find_opf_path(files) {
        Some(p) => p,
        None => return,
    };

    let data = match files.get(&opf_path) {
        Some(d) => d,
        None => return,
    };

    let text = decode_text(data);
    let dc_lang_re = Regex::new(r"(?is)<(dc:language|language)\b([^>]*)>(.*?)</(dc:language|language)>").unwrap();
    let metadata_open_re = Regex::new(r"(?i)<(\w*:?metadata)\b[^>]*>").unwrap();
    let lang_code_re = Regex::new(r"(?i)^[a-z]{2,3}(-[a-z0-9]{2,8})*$").unwrap();
    let bad_langs: HashSet<&str> = ["", "und", "unknown", "none", "null", "xx"].iter().cloned().collect();

    if let Some(caps) = dc_lang_re.captures(&text) {
        let full_match = caps.get(0).unwrap();
        let tag_name = caps.get(1).unwrap().as_str();
        let attrs = caps.get(2).unwrap().as_str();
        let current_val = caps.get(3).unwrap().as_str().trim();
        let close_tag = caps.get(4).unwrap().as_str();
        if !tag_name.eq_ignore_ascii_case(close_tag) {
            return;
        }

        if bad_langs.contains(current_val.to_lowercase().as_str()) || !lang_code_re.is_match(current_val) {
            let new_tag = format!("<{}{}>{}</{}>", tag_name, attrs, default_lang, tag_name);
            let mut new_text = String::with_capacity(text.len());
            new_text.push_str(&text[..full_match.start()]);
            new_text.push_str(&new_tag);
            new_text.push_str(&text[full_match.end()..]);

            files.insert(opf_path, encode_xml_utf8(&new_text));
            changes.push(format!("language: {:?} -> {:?}", current_val, default_lang));
        }
        return;
    }

    // No language tag found — insert right after <metadata>
    if let Some(mat) = metadata_open_re.find(&text) {
        let mut new_text = String::with_capacity(text.len() + 60);
        new_text.push_str(&text[..mat.end()]);
        new_text.push_str(&format!("\n    <dc:language>{}</dc:language>", default_lang));
        new_text.push_str(&text[mat.end()..]);

        files.insert(opf_path, encode_xml_utf8(&new_text));
        changes.push(format!("language: missing -> {:?}", default_lang));
    }
}

/// Fix 3: Body ID links that dead-end on Kindle
pub fn fix_body_id_links(files: &mut HashMap<String, Vec<u8>>, changes: &mut Vec<String>) {
    let body_id_re = Regex::new(r#"(?i)<body\b[^>]*\bid\s*=\s*["']([^"']+)["']"#).unwrap();
    let href_re = Regex::new(r#"(?i)(href\s*=\s*)(["'])([^"']+)(["'])"#).unwrap();

    let mut body_ids: HashMap<String, String> = HashMap::new();
    let mut folded_paths: HashMap<String, String> = HashMap::new();
    for (name, data) in files.iter() {
        folded_paths.insert(archive_lookup_key(name), name.clone());
        let lower = name.to_lowercase();
        if !XHTML_EXT.iter().any(|ext| lower.ends_with(ext)) {
            continue;
        }
        let text = decode_text(data);
        if let Some(caps) = body_id_re.captures(&text) {
            body_ids.insert(name.clone(), caps.get(1).unwrap().as_str().to_string());
        }
    }

    if body_ids.is_empty() {
        return;
    }

    let exact_paths: HashSet<String> = files.keys().cloned().collect();
    let names: Vec<String> = files.keys().cloned().collect();
    for name in names {
        let lower = name.to_lowercase();
        if !XHTML_EXT.iter().any(|ext| lower.ends_with(ext)) {
            continue;
        }

        let text = decode_text(&files[&name]);
        let base_dir = posix_dirname(&name);
        let mut hit_count = 0;

        let new_text = href_re.replace_all(&text, |caps: &regex::Captures| -> String {
            let prefix = caps.get(1).unwrap().as_str();
            let quote1 = caps.get(2).unwrap().as_str();
            let href = caps.get(3).unwrap().as_str();
            let quote2 = caps.get(4).unwrap().as_str();
            if quote1 != quote2 {
                return caps.get(0).unwrap().as_str().to_string();
            }

            let href_lower = href.to_ascii_lowercase();
            if !href.contains('#')
                || href_lower.starts_with("http:")
                || href_lower.starts_with("https:")
                || href_lower.starts_with("mailto:")
            {
                return caps.get(0).unwrap().as_str().to_string();
            }

            let mut parts = href.splitn(2, '#');
            let target = parts.next().unwrap_or("");
            let frag = parts.next().unwrap_or("");

            let expected_id = if target.is_empty() {
                body_ids.get(&name)
            } else {
                resolve_present(base_dir, target, &exact_paths, &folded_paths)
                    .and_then(|resolved| body_ids.get(&resolved))
            };
            if expected_id.is_some_and(|id| id == frag) {
                hit_count += 1;
                return format!("{}{}{}{}", prefix, quote1, target, quote2);
            }

            caps.get(0).unwrap().as_str().to_string()
        });

        if hit_count > 0 {
            files.insert(name.clone(), encode_xml_utf8(&new_text));
            changes.push(format!("body-id: stripped {} link fragment(s) in {}", hit_count, name));
        }
    }
}

/// Fix 4: Stray images that crash Kindle's renderer
pub fn fix_stray_images(files: &mut HashMap<String, Vec<u8>>, changes: &mut Vec<String>) {
    let present: HashSet<String> = files.keys().cloned().collect();
    let folded: HashMap<String, String> = files.keys().map(|k| (archive_lookup_key(k), k.clone())).collect();
    let img_or_comment_re = Regex::new(r#"(?is)<!--.*?-->|<img\b(?:[^>"']|"[^"]*"|'[^']*')*>"#).unwrap();
    let img_src_re = Regex::new(r#"(?i)(?:^|\s)src\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap();
    let unquoted_src_re = Regex::new(r#"(?i)\ssrc\s*=\s*[^\s"'>]"#).unwrap();
    let scheme_re = Regex::new(r"(?i)^[a-z][a-z0-9+.-]*:").unwrap();

    let names: Vec<String> = files.keys().cloned().collect();
    for name in names {
        let lower = name.to_lowercase();
        if !XHTML_EXT.iter().any(|ext| lower.ends_with(ext)) {
            continue;
        }

        let text = decode_text(&files[&name]);
        let base_dir = posix_dirname(&name);
        let mut removed_count = 0;

        let new_text = img_or_comment_re.replace_all(&text, |caps: &regex::Captures| -> String {
            let tag = caps.get(0).unwrap().as_str();
            if tag.starts_with("<!--") {
                return tag.to_string();
            }
            let src = img_src_re
                .captures(tag)
                .and_then(|c| c.get(1).or_else(|| c.get(2)))
                .map(|m| m.as_str().trim())
                .unwrap_or("");

            if scheme_re.is_match(src) || (src.is_empty() && unquoted_src_re.is_match(tag)) {
                return tag.to_string();
            }

            if !src.is_empty() && resolve_present(base_dir, src, &present, &folded).is_some() {
                return tag.to_string();
            }

            removed_count += 1;
            String::new()
        });

        if removed_count > 0 {
            files.insert(name.clone(), encode_xml_utf8(&new_text));
            changes.push(format!("stray-img: removed {} broken <img> in {}", removed_count, name));
        }
    }
}

/// Repack the EPUB according to the spec:
/// mimetype must be first and uncompressed (Stored),
/// while other files are Deflated.
pub fn repack<P: AsRef<Path>>(
    names: &[String],
    files: &HashMap<String, Vec<u8>>,
    dest_path: P,
) -> Result<(), EpubFixError> {
    let file = File::create(dest_path.as_ref())?;
    let mut zip = zip::ZipWriter::new(file);

    let mut order = Vec::new();
    for n in names {
        if files.contains_key(n) {
            order.push(n.clone());
        }
    }
    for n in files.keys() {
        if !order.contains(n) {
            order.push(n.clone());
        }
    }

    if let Some(pos) = order.iter().position(|x| x == "mimetype") {
        order.remove(pos);
    }
    order.insert(0, "mimetype".to_string());

    let mimetype_content = files
        .get("mimetype")
        .map(|v| v.as_slice())
        .unwrap_or(b"application/epub+zip");

    // Write mimetype stored (uncompressed)
    let stored_options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    zip.start_file("mimetype", stored_options)?;
    zip.write_all(mimetype_content)?;

    // Write all other entries deflated
    let deflated_options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for name in &order[1..] {
        if let Some(data) = files.get(name) {
            zip.start_file(name, deflated_options)?;
            zip.write_all(data)?;
        }
    }

    zip.finish()?;
    Ok(())
}

/// Validate that repacked EPUB matches all requirements.
pub fn validate_epub<P: AsRef<Path>>(path: P) -> Result<(), EpubFixError> {
    let file = File::open(path.as_ref())?;
    let mut archive = zip::ZipArchive::new(file)?;

    if archive.is_empty() {
        return Err(EpubFixError::ValidationError("archive is empty".to_string()));
    }

    // Verify first entry is mimetype
    {
        let mut first_entry = archive.by_index(0)?;
        if !matches!(first_entry.name().as_deref(), Ok("mimetype")) {
            return Err(EpubFixError::ValidationError(
                "mimetype is not the first entry".to_string(),
            ));
        }
        let mut mimetype_data = Vec::new();
        first_entry.read_to_end(&mut mimetype_data)?;
        if mimetype_data.trim_ascii() != b"application/epub+zip" {
            return Err(EpubFixError::ValidationError("mimetype content is wrong".to_string()));
        }
    }

    // Read and verify all entries with bounded memory
    let mut names = Vec::new();
    let mut container_content = None;
    let mut left = MAX_UNPACKED_BYTES;
    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        let name = entry.name().map(|n| n.into_owned()).unwrap_or_default();
        let data = read_entry(entry, left)?;
        left -= data.len();
        if name == "META-INF/container.xml" {
            container_content = Some(data);
        }
        names.push(name);
    }

    let container_data =
        container_content.ok_or_else(|| EpubFixError::ValidationError("META-INF/container.xml missing".to_string()))?;

    let mut temp_files = HashMap::new();
    temp_files.insert("META-INF/container.xml".to_string(), container_data);
    if let Some(opf) = find_opf_path(&temp_files) {
        if !names.contains(&opf) {
            return Err(EpubFixError::ValidationError(format!(
                "OPF {} referenced but missing",
                opf
            )));
        }
    }

    Ok(())
}

/// Apply all Kindle fixes to `path`.
pub fn fix_epub<P: AsRef<Path>>(
    path: P,
    in_place: bool,
    dest: Option<&Path>,
    default_lang: &str,
) -> Result<Vec<String>, EpubFixError> {
    let path_ref = path.as_ref();
    let (names, mut files) = read_all(path_ref)?;

    let mut changes = Vec::new();
    fix_encoding(&mut files, &mut changes);
    fix_language(&mut files, &mut changes, default_lang);
    fix_body_id_links(&mut files, &mut changes);
    fix_stray_images(&mut files, &mut changes);

    let target_path = dest.unwrap_or(path_ref);
    if changes.is_empty() && in_place && target_path == path_ref {
        return Ok(changes);
    }

    let target_dir = target_path.parent().unwrap_or_else(|| Path::new("."));
    let temp_file = tempfile::Builder::new().suffix(".epub").tempfile_in(target_dir)?;

    let temp_path = temp_file.path().to_path_buf();
    // Close temp_file handle so repack can overwrite it
    drop(temp_file);

    let repack_result = repack(&names, &files, &temp_path);
    if let Err(err) = repack_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err);
    }

    let val_result = validate_epub(&temp_path);
    if let Err(err) = val_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err);
    }

    std::fs::rename(&temp_path, target_path)?;
    Ok(changes)
}
