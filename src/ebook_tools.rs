use image::GenericImageView;
use regex::Regex;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use thiserror::Error;

use crate::native::{self, epub_meta, NativeError};

pub const CONVERTIBLE: &[&str] = &[
    ".mobi", ".azw", ".azw3", ".prc", ".lit", ".pdf", ".fb2", ".rtf", ".txt", ".doc", ".docx", ".html", ".htm", ".cbz",
    ".cbr", ".pdb",
];

pub const METADATA_POOR: &[&str] = &[
    ".txt", ".rtf", ".html", ".htm", ".pdf", ".cbz", ".cbr", ".doc", ".docx", ".pdb",
];

pub const OPEN_LIBRARY: &str = "https://openlibrary.org/search.json";
pub const COVER_URL: &str = "https://covers.openlibrary.org/b/id/{cover_id}-L.jpg";
pub const USER_AGENT: &str = "kindle-sender/1.0 (personal ebook tool)";

#[derive(Error, Debug)]
pub enum ToolError {
    #[error("tool error: {0}")]
    Failed(String),
    #[error("tool not found: {0}")]
    NotFound(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Network error: {0}")]
    Network(String),
}

pub fn which(name: &str) -> Result<PathBuf, ToolError> {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(meta) = candidate.metadata() {
                        if meta.permissions().mode() & 0o111 != 0 {
                            return Ok(candidate);
                        }
                    }
                }
                #[cfg(not(unix))]
                return Ok(candidate);
            }
        }
    }
    Err(ToolError::NotFound(format!(
        "{} not found — install calibre (e.g. sudo dnf install calibre)",
        name
    )))
}

pub fn tools_available() -> HashMap<String, bool> {
    let mut map = HashMap::new();
    map.insert("ebook-convert".to_string(), which("ebook-convert").is_ok());
    map.insert("ebook-meta".to_string(), which("ebook-meta").is_ok());
    map
}

pub fn run_tool(args: &[&str]) -> Result<String, ToolError> {
    if args.is_empty() {
        return Err(ToolError::Failed("empty command".to_string()));
    }
    let prog = which(args[0])?;
    let output = Command::new(prog)
        .args(&args[1..])
        .output()
        .map_err(|e| ToolError::Failed(e.to_string()))?;

    if !output.status.success() {
        let err_text = String::from_utf8_lossy(&output.stderr);
        let out_text = String::from_utf8_lossy(&output.stdout);
        let text = if !err_text.trim().is_empty() {
            err_text
        } else {
            out_text
        };
        let last_line = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("failed");
        return Err(ToolError::Failed(last_line.to_string()));
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Converts with the built-in converters, falling back to calibre if they cannot cope.
/// Returns the engine that did the work.
pub fn convert_book<P: AsRef<Path>, Q: AsRef<Path>>(src: P, dest: Q) -> Result<&'static str, ToolError> {
    let ext = src
        .as_ref()
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_lowercase()))
        .unwrap_or_default();

    if native::handles(&ext) {
        match native::convert(src.as_ref(), dest.as_ref(), &ext) {
            Ok(()) => return Ok("built-in"),
            Err(NativeError::Drm) => return Err(ToolError::Failed(NativeError::Drm.to_string())),
            Err(native_err) => {
                // Keep the built-in reason: it is the useful one if calibre is absent or fails too.
                let _ = std::fs::remove_file(dest.as_ref());
                return match convert_to_epub(src, dest) {
                    Ok(_) => Ok("calibre"),
                    Err(ToolError::NotFound(_)) => Err(ToolError::Failed(native_err.to_string())),
                    Err(e) => Err(ToolError::Failed(format!("{}; calibre also failed: {}", native_err, e))),
                };
            }
        }
    }
    convert_to_epub(src, dest).map(|_| "calibre")
}

pub fn convert_to_epub<P: AsRef<Path>, Q: AsRef<Path>>(src: P, dest: Q) -> Result<PathBuf, ToolError> {
    let src_str = src.as_ref().to_string_lossy();
    let dest_str = dest.as_ref().to_string_lossy();

    run_tool(&["ebook-convert", &src_str, &dest_str])?;
    if !dest.as_ref().exists() {
        return Err(ToolError::Failed("ebook-convert produced no output".to_string()));
    }
    Ok(dest.as_ref().to_path_buf())
}

pub fn read_metadata<P: AsRef<Path>>(path: P) -> Result<HashMap<String, String>, ToolError> {
    if let Ok(m) = epub_meta::read(path.as_ref()) {
        let mut meta = HashMap::new();
        if let Some(t) = m.title {
            meta.insert("title".to_string(), t);
        }
        if !m.authors.is_empty() {
            meta.insert("author(s)".to_string(), m.authors.join(" & "));
        }
        return Ok(meta);
    }
    let path_str = path.as_ref().to_string_lossy();
    let out = run_tool(&["ebook-meta", &path_str])?;

    let meta_re = Regex::new(r"^([^:]+?)\s*:\s*(.*)$").unwrap();
    let mut meta = HashMap::new();

    for line in out.lines() {
        if let Some(caps) = meta_re.captures(line) {
            let key = caps.get(1).unwrap().as_str().trim().to_lowercase();
            let val = caps.get(2).unwrap().as_str().trim().to_string();
            meta.insert(key, val);
        }
    }

    Ok(meta)
}

pub fn guess_from_filename<P: AsRef<Path>>(path: P) -> (Option<String>, Option<String>) {
    let stem = match path.as_ref().file_stem().and_then(|s| s.to_str()) {
        Some(s) => s.replace('_', " ").trim().to_string(),
        None => return (None, None),
    };

    let parts_re = Regex::new(r"\s+-\s+").unwrap();
    let parts: Vec<&str> = parts_re
        .split(&stem)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    if parts.len() >= 2 {
        let first = parts[0];
        let last = parts[parts.len() - 1];
        // "Author - Title" if first chunk looks like a person's name (<= 4 words, not starting with digit)
        if first.split_whitespace().count() <= 4 && !first.starts_with(|c: char| c.is_ascii_digit()) {
            return (Some(last.to_string()), Some(first.to_string()));
        }
        return (Some(first.to_string()), None);
    }

    if !stem.is_empty() {
        (Some(stem), None)
    } else {
        (None, None)
    }
}

pub fn sidecar_opf<P: AsRef<Path>>(src_path: P) -> Option<PathBuf> {
    let parent = src_path.as_ref().parent()?;
    let opf = parent.join("metadata.opf");
    if opf.is_file() {
        Some(opf)
    } else {
        None
    }
}

pub fn sort_name(author: &str) -> String {
    let parts: Vec<&str> = author.split_whitespace().collect();
    if parts.len() < 2 {
        return author.to_string();
    }
    let last = parts[parts.len() - 1];
    let rest = parts[..parts.len() - 1].join(" ");
    format!("{}, {}", last, rest)
}

fn placeholder_title(title: Option<&str>, path: &Path) -> bool {
    let title = match title {
        Some(t) => t.trim().to_lowercase(),
        None => return true,
    };
    if title.is_empty() || title == "unknown" {
        return true;
    }
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        if title == stem.to_lowercase() {
            return true;
        }
    }
    false
}

fn placeholder_author(author: Option<&str>, title: Option<&str>, stem: Option<&str>) -> bool {
    let val = match author {
        Some(a) => a.trim().to_lowercase(),
        None => return true,
    };
    if val.is_empty() || val == "unknown" || val == "unknown author" || val == "anonymous" || val == "calibre" {
        return true;
    }
    if let Some(t) = title {
        if val == t.trim().to_lowercase() {
            return true;
        }
    }
    if let Some(s) = stem {
        let s_lower = s.trim().to_lowercase();
        if val == s_lower || val == s_lower.replace('_', " ") {
            return true;
        }
    }
    false
}

pub fn fix_metadata<P: AsRef<Path>>(epub_path: P, source_path: Option<&Path>) -> Result<Vec<String>, ToolError> {
    let epub_ref = epub_path.as_ref();
    let src_ref = source_path.unwrap_or(epub_ref);
    let mut changes = Vec::new();

    if let Some(opf) = sidecar_opf(src_ref) {
        epub_meta::merge_opf(epub_ref, &opf).map_err(|e| ToolError::Failed(e.to_string()))?;
        changes.push(format!(
            "metadata: embedded from {}",
            opf.file_name().unwrap().to_string_lossy()
        ));
        return Ok(changes);
    }

    let meta = read_metadata(epub_ref)?;
    let title = meta.get("title").map(|s| s.as_str());
    let mut author = meta.get("author(s)").map(|s| s.as_str());

    // Strip trailing brackets [tags]
    let bracket_re = Regex::new(r"\s*\[[^\]]*\]\s*$").unwrap();
    let cleaned_author;
    if let Some(a) = author {
        cleaned_author = bracket_re.replace(a, "").trim().to_string();
        author = Some(&cleaned_author);
    }

    let stem = src_ref.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let (guess_title, guess_author) = guess_from_filename(src_ref);

    let ext = src_ref
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_lowercase()))
        .unwrap_or_default();
    let trust_filename = METADATA_POOR.contains(&ext.as_str());

    let mut edit = epub_meta::Edit::default();

    if let Some(ref gt) = guess_title {
        if trust_filename || placeholder_title(title, src_ref) {
            edit.title = Some(gt.clone());
            edit.title_sort = Some(gt.clone());
            changes.push(format!("metadata: title -> {:?}", gt));
        }
    }

    if let Some(ref ga) = guess_author {
        if trust_filename || placeholder_author(author, title, Some(stem)) {
            edit.author = Some(ga.clone());
            edit.author_sort = Some(sort_name(ga));
            changes.push(format!("metadata: author -> {:?}", ga));
        }
    } else if placeholder_author(author, title, Some(stem)) {
        if let Some(a) = author {
            if a.to_lowercase() != "unknown" && !a.is_empty() {
                edit.author = Some("Unknown".to_string());
                changes.push(format!("metadata: cleared bogus author {:?}", a));
            }
        }
    }

    if edit.title.is_some() || edit.author.is_some() {
        epub_meta::edit(epub_ref, &edit).map_err(|e| ToolError::Failed(e.to_string()))?;
    }

    Ok(changes)
}

pub fn has_real_cover<P: AsRef<Path>>(epub_path: P, max_colors: usize) -> bool {
    let file = match File::open(epub_path.as_ref()) {
        Ok(f) => f,
        Err(_) => return true,
    };
    let mut archive = match zip::ZipArchive::new(file) {
        Ok(a) => a,
        Err(_) => return true,
    };

    let cover_re1 = Regex::new(r"(?i)cover.*\.(jpe?g|png)$").unwrap();
    let cover_re2 = Regex::new(r"(?i)\.(jpe?g|png)$").unwrap();

    let mut candidates = Vec::new();
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            let name = entry.name().map(|n| n.into_owned()).unwrap_or_default();
            if cover_re1.is_match(&name) || (cover_re2.is_match(&name) && name.to_lowercase().contains("cover")) {
                candidates.push(name);
            }
        }
    }

    if candidates.is_empty() {
        return false;
    }

    candidates.sort_by_key(|n| n.len());
    let best_name = &candidates[0];

    let mut entry = match archive.by_name(best_name) {
        Ok(e) => e,
        Err(_) => return true,
    };

    let mut data = Vec::new();
    if entry.read_to_end(&mut data).is_err() {
        return true;
    }

    let img = match image::load_from_memory(&data) {
        Ok(im) => im,
        Err(_) => return true,
    };

    let thumb = img.thumbnail(256, 256);
    let mut colors = HashSet::new();
    for (_x, _y, pixel) in thumb.pixels() {
        colors.insert(pixel.0);
        if colors.len() > max_colors {
            return true;
        }
    }

    false
}

#[derive(Deserialize)]
struct OpenLibraryDoc {
    title: Option<String>,
    author_name: Option<Vec<String>>,
    cover_i: Option<i64>,
}

#[derive(Deserialize)]
struct OpenLibraryResponse {
    docs: Option<Vec<OpenLibraryDoc>>,
}

pub fn search_openlibrary_cover(title: &str, author: Option<&str>) -> Option<String> {
    search_openlibrary_cover_at(OPEN_LIBRARY, COVER_URL, title, author)
}

fn search_openlibrary_cover_at(
    search_url: &str,
    cover_url_template: &str,
    title: &str,
    author: Option<&str>,
) -> Option<String> {
    let mut query = vec![("title", title), ("limit", "5")];
    if let Some(a) = author {
        query.push(("author", a));
    }

    let resp = ureq::get(search_url)
        .set("User-Agent", USER_AGENT)
        .query_pairs(query)
        .timeout(std::time::Duration::from_secs(15))
        .call()
        .ok()?;

    let ol_data: OpenLibraryResponse = resp.into_json().ok()?;
    let docs = ol_data.docs?;

    let word_re = Regex::new(r"\w+").unwrap();
    let title_words = |s: &str| -> Vec<String> {
        let mut w: Vec<String> = word_re
            .find_iter(&s.to_lowercase())
            .map(|m| m.as_str().to_string())
            .collect();
        if matches!(w.first().map(String::as_str), Some("the" | "a" | "an")) && w.len() > 1 {
            w.remove(0);
        }
        w
    };
    let want_exact = title_words(title);
    let want: HashSet<String> = word_re
        .find_iter(&title.to_lowercase())
        .map(|m| m.as_str().to_string())
        .filter(|w| w.len() > 2)
        .collect();

    let surname = author
        .and_then(|a| a.split_whitespace().last())
        .map(|s| s.to_lowercase());

    for doc in docs {
        let cover_id = match doc.cover_i {
            Some(id) if id > 0 => id,
            _ => continue,
        };

        let doc_title = doc.title.unwrap_or_default().to_lowercase();
        if let Some(ref sur) = surname {
            let got: HashSet<String> = word_re
                .find_iter(&doc_title)
                .map(|m| m.as_str().to_string())
                .filter(|w| w.len() > 2)
                .collect();
            if !want.is_empty() && want.is_disjoint(&got) {
                continue;
            }
            let authors = doc.author_name.unwrap_or_default().join(" ").to_lowercase();
            if !authors.contains(sur) {
                continue;
            }
        } else {
            // Without an author, require near-exact title match so personal docs
            // never get an unrelated cover from a single shared word.
            let got_exact = title_words(&doc_title);
            if want_exact.is_empty() || got_exact != want_exact {
                continue;
            }
        }

        return Some(cover_url_template.replace("{cover_id}", &cover_id.to_string()));
    }

    None
}

fn usable_cover_author(author: &str) -> Option<&str> {
    let trimmed = author.trim();
    if trimmed.is_empty()
        || matches!(
            trimmed.to_lowercase().as_str(),
            "unknown" | "unknown author" | "anonymous" | "calibre"
        )
    {
        None
    } else {
        Some(trimmed)
    }
}

pub fn fetch_cover<P: AsRef<Path>>(epub_path: P) -> Result<Vec<String>, ToolError> {
    fetch_cover_from(epub_path.as_ref(), OPEN_LIBRARY, COVER_URL)
}

fn fetch_cover_from(epub_path: &Path, search_url: &str, cover_url_template: &str) -> Result<Vec<String>, ToolError> {
    let meta = read_metadata(epub_path)?;
    let title = meta.get("title").map(|s| s.as_str()).unwrap_or("");
    let bracket_re = Regex::new(r"\s*\[[^\]]*\]\s*$").unwrap();
    let author = meta
        .get("author(s)")
        .map(|s| bracket_re.replace(s, "").trim().to_string())
        .and_then(|s| usable_cover_author(&s).map(str::to_string));

    if title.is_empty() || title.eq_ignore_ascii_case("unknown") {
        return Ok(Vec::new());
    }

    let url = match search_openlibrary_cover_at(search_url, cover_url_template, title, author.as_deref()) {
        Some(u) => u,
        None => return Ok(Vec::new()),
    };

    let resp = ureq::get(&url)
        .set("User-Agent", USER_AGENT)
        .timeout(std::time::Duration::from_secs(15))
        .call()
        .map_err(|e| ToolError::Network(e.to_string()))?;

    let mut data = Vec::new();
    resp.into_reader()
        .read_to_end(&mut data)
        .map_err(|e| ToolError::Network(e.to_string()))?;

    if data.len() < 3000 {
        return Ok(Vec::new());
    }

    epub_meta::set_cover(epub_path, &data).map_err(|e| ToolError::Failed(e.to_string()))?;

    Ok(vec![format!("cover: fetched from Open Library for {:?}", title)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_guess_from_filename() {
        let (title, author) = guess_from_filename("Terry Pratchett - Mort.epub");
        assert_eq!(title, Some("Mort".to_string()));
        assert_eq!(author, Some("Terry Pratchett".to_string()));

        let (title, author) = guess_from_filename("01 - First Chapter.epub");
        assert_eq!(title, Some("01".to_string()));
        assert_eq!(author, None);

        let (title, author) = guess_from_filename("JustTitle.mobi");
        assert_eq!(title, Some("JustTitle".to_string()));
        assert_eq!(author, None);
    }

    #[test]
    fn test_sort_name() {
        assert_eq!(sort_name("Terry Pratchett"), "Pratchett, Terry");
        assert_eq!(sort_name("H. G. Wells"), "Wells, H. G.");
        assert_eq!(sort_name("Plato"), "Plato");
    }

    #[test]
    fn test_fetch_cover_ignores_placeholder_unknown_author() {
        use std::io::Write;
        use std::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let txt = dir.path().join("Mort.txt");
        std::fs::write(&txt, "Death came for Mort.").unwrap();
        let epub = dir.path().join("Mort.epub");
        crate::native::convert(&txt, &epub, ".txt").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut buf = [0u8; 2048];
                let n = std::io::Read::read(&mut stream, &mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /search.json") {
                    let has_author = req.contains("author=");
                    let body = if has_author {
                        r#"{"docs":[]}"#
                    } else {
                        r#"{"docs":[{"title":"Mort","author_name":["Terry Pratchett"],"cover_i":123}]}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = std::io::Write::write_all(&mut stream, resp.as_bytes());
                    if has_author {
                        break;
                    }
                } else if req.starts_with("GET /cover/123.jpg") {
                    let mut img = b"\xFF\xD8\xFF\xE0".to_vec();
                    img.resize(3500, 0);
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        img.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(&img);
                }
            }
        });

        let search_url = format!("http://{}/search.json", addr);
        let cover_tmpl = format!("http://{}/cover/{{cover_id}}.jpg", addr);
        let changes = fetch_cover_from(&epub, &search_url, &cover_tmpl).unwrap();
        let _ = handle.join();
        assert_eq!(
            changes.len(),
            1,
            "expected cover to be fetched when author is placeholder Unknown"
        );
    }

    #[test]
    fn k4_authorless_cover_lookup_requires_near_exact_title() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            let body = r#"{"docs":[{"title":"The Art of War","author_name":["Sun Tzu"],"cover_i":123}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = std::io::Write::write_all(&mut stream, resp.as_bytes());
        });

        let url = format!("http://{}/search.json", addr);
        let got = search_openlibrary_cover_at(&url, "http://covers/{cover_id}.jpg", "The Art of Cooking", None);
        handle.join().unwrap();
        assert!(
            got.is_none(),
            "expected None for unrelated authorless match, got {:?}",
            got
        );
    }
}
