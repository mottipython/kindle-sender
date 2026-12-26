use kindle_sender::epub_fix::fix_epub;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::CompressionMethod;

const CONTAINER: &str = r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf"
    media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;

const OPF_TEMPLATE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Broken Book</dc:title>
    <dc:creator>Test Author</dc:creator>
    <dc:identifier id="id">urn:uuid:1234</dc:identifier>
    {LANG}
  </metadata>
  <manifest>
    <item id="toc" href="toc.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch1" href="chapter1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="toc"/><itemref idref="ch1"/></spine>
</package>"#;

const TOC: &str = r#"<html xmlns="http://www.w3.org/1999/xhtml"><head><title>TOC</title></head>
<body id="toc-top">
<a href="chapter1.xhtml#chap1-body">Chapter One</a>
<a href="chapter1.xhtml#real-anchor">Deep link</a>
<a href="https://example.com/x#frag">External</a>
</body></html>"#;

const CHAPTER: &str = r#"<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Ch1</title></head>
<body id="chap1-body">
<h1>Café naïve résumé</h1>
<p id="real-anchor">Text</p>
<img src="missing.jpg" alt="gone"/>
<img src="there.png" alt="ok"/>
<img alt="no src"/>
</body></html>"#;

fn build_epub(path: &Path, lang: &str) {
    let file = File::create(path).unwrap();
    let mut zip = zip::ZipWriter::new(file);

    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    zip.start_file("mimetype", stored).unwrap();
    zip.write_all(b"application/epub+zip").unwrap();

    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    zip.start_file("META-INF/container.xml", deflated).unwrap();
    zip.write_all(CONTAINER.as_bytes()).unwrap();

    let opf = OPF_TEMPLATE.replace("{LANG}", lang);
    zip.start_file("OEBPS/content.opf", deflated).unwrap();
    zip.write_all(opf.as_bytes()).unwrap();

    zip.start_file("OEBPS/toc.xhtml", deflated).unwrap();
    zip.write_all(TOC.as_bytes()).unwrap();

    zip.start_file("OEBPS/chapter1.xhtml", deflated).unwrap();
    zip.write_all(CHAPTER.as_bytes()).unwrap();

    zip.start_file("OEBPS/there.png", deflated).unwrap();
    zip.write_all(b"\x89PNG\r\n\x1a\n fake").unwrap();

    zip.finish().unwrap();
}

fn read_entry(path: &Path, name: &str) -> String {
    let file = File::open(path).unwrap();
    let mut archive = zip::ZipArchive::new(file).unwrap();
    let mut entry = archive.by_name(name).unwrap();
    let mut s = String::new();
    entry.read_to_string(&mut s).unwrap();
    s
}

#[test]
fn test_epub_fixes_invalid_and_missing_language() {
    let tmp = tempdir().unwrap();

    for (label, lang) in [
        ("invalid dc:language", "<dc:language>und</dc:language>"),
        ("missing dc:language", ""),
    ] {
        let book = tmp.path().join("broken.epub");
        build_epub(&book, lang);

        let changes = fix_epub(&book, true, None, "en").unwrap();
        println!("\n{}: {} change(s)", label, changes.len());
        for c in &changes {
            println!("   - {}", c);
        }

        let opf = read_entry(&book, "OEBPS/content.opf");
        let toc = read_entry(&book, "OEBPS/toc.xhtml");
        let chapter = read_entry(&book, "OEBPS/chapter1.xhtml");

        assert!(opf.contains("<dc:language>en</dc:language>"), "language set to en");
        assert!(chapter.starts_with("<?xml"), "XML declaration prepended");
        let first_line = chapter.lines().next().unwrap_or("");
        assert!(first_line.contains("utf-8"), "declaration names utf-8");
        assert!(chapter.contains("Café naïve"), "accents survived the round trip");
        assert!(toc.contains(r#"href="chapter1.xhtml""#), "body-id fragment stripped");
        assert!(toc.contains(r#"href="chapter1.xhtml#real-anchor""#), "real anchor kept");
        assert!(
            toc.contains(r#"href="https://example.com/x#frag""#),
            "external link kept"
        );
        assert!(!chapter.contains("missing.jpg"), "stray img removed");
        assert!(chapter.contains("there.png"), "valid img kept");
        assert!(!chapter.contains(r#"alt="no src""#), "src-less img removed");

        let file = File::open(&book).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        assert_eq!(
            archive.by_index(0).unwrap().name().unwrap(),
            "mimetype",
            "mimetype first in archive"
        );
        assert_eq!(
            archive.by_index(0).unwrap().compression(),
            CompressionMethod::Stored,
            "mimetype stored uncompressed"
        );
        assert_eq!(archive.len(), 6, "no entries lost");
    }

    // Idempotence: a second pass should find nothing left to fix.
    let book = tmp.path().join("broken.epub");
    let second = fix_epub(&book, true, None, "en").unwrap();
    assert!(second.is_empty(), "second run is a no-op");

    // A clean book must be left completely alone.
    let clean = tmp.path().join("clean.epub");
    build_epub(&clean, "<dc:language>en</dc:language>");
    fix_epub(&clean, true, None, "en").unwrap(); // normalizes it
    let before = std::fs::read(&clean).unwrap();
    let changes_clean = fix_epub(&clean, true, None, "en").unwrap();
    assert!(changes_clean.is_empty());
    assert_eq!(std::fs::read(&clean).unwrap(), before, "already-clean book untouched");
}

#[test]
fn test_read_all_ignores_bogus_zip64_size() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("bogus_size.epub");
    let name = b"test.txt";
    let mut extra = Vec::new();
    extra.extend_from_slice(&0x0001u16.to_le_bytes());
    extra.extend_from_slice(&16u16.to_le_bytes());
    extra.extend_from_slice(&0x7FFF_FFFF_FFFF_FFFFu64.to_le_bytes());
    extra.extend_from_slice(&0u64.to_le_bytes());

    let mut lfh = Vec::new();
    lfh.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    lfh.extend_from_slice(&45u16.to_le_bytes());
    lfh.extend_from_slice(&0u16.to_le_bytes());
    lfh.extend_from_slice(&0u16.to_le_bytes());
    lfh.extend_from_slice(&0u16.to_le_bytes());
    lfh.extend_from_slice(&0u16.to_le_bytes());
    lfh.extend_from_slice(&0u32.to_le_bytes());
    lfh.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    lfh.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    lfh.extend_from_slice(&(name.len() as u16).to_le_bytes());
    lfh.extend_from_slice(&(extra.len() as u16).to_le_bytes());
    lfh.extend_from_slice(name);
    lfh.extend_from_slice(&extra);

    let mut cdh = Vec::new();
    cdh.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    cdh.extend_from_slice(&45u16.to_le_bytes());
    cdh.extend_from_slice(&45u16.to_le_bytes());
    cdh.extend_from_slice(&0u16.to_le_bytes());
    cdh.extend_from_slice(&0u16.to_le_bytes());
    cdh.extend_from_slice(&0u16.to_le_bytes());
    cdh.extend_from_slice(&0u16.to_le_bytes());
    cdh.extend_from_slice(&0u32.to_le_bytes());
    cdh.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    cdh.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    cdh.extend_from_slice(&(name.len() as u16).to_le_bytes());
    cdh.extend_from_slice(&(extra.len() as u16).to_le_bytes());
    cdh.extend_from_slice(&0u16.to_le_bytes());
    cdh.extend_from_slice(&0u16.to_le_bytes());
    cdh.extend_from_slice(&0u16.to_le_bytes());
    cdh.extend_from_slice(&0u32.to_le_bytes());
    cdh.extend_from_slice(&0u32.to_le_bytes());
    cdh.extend_from_slice(name);
    cdh.extend_from_slice(&extra);

    let cd_off = lfh.len() as u64;
    let mut eocd64 = Vec::new();
    eocd64.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
    eocd64.extend_from_slice(&44u64.to_le_bytes());
    eocd64.extend_from_slice(&45u16.to_le_bytes());
    eocd64.extend_from_slice(&45u16.to_le_bytes());
    eocd64.extend_from_slice(&0u32.to_le_bytes());
    eocd64.extend_from_slice(&0u32.to_le_bytes());
    eocd64.extend_from_slice(&1u64.to_le_bytes());
    eocd64.extend_from_slice(&1u64.to_le_bytes());
    eocd64.extend_from_slice(&(cdh.len() as u64).to_le_bytes());
    eocd64.extend_from_slice(&cd_off.to_le_bytes());

    let mut loc64 = Vec::new();
    loc64.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
    loc64.extend_from_slice(&0u32.to_le_bytes());
    loc64.extend_from_slice(&(cd_off + cdh.len() as u64).to_le_bytes());
    loc64.extend_from_slice(&1u32.to_le_bytes());

    let mut eocd = Vec::new();
    eocd.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    eocd.extend_from_slice(&1u16.to_le_bytes());
    eocd.extend_from_slice(&1u16.to_le_bytes());
    eocd.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    eocd.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());

    let mut data = lfh;
    data.extend_from_slice(&cdh);
    data.extend_from_slice(&eocd64);
    data.extend_from_slice(&loc64);
    data.extend_from_slice(&eocd);
    std::fs::write(&path, data).unwrap();

    let (names, files) = kindle_sender::epub_fix::read_all(&path).unwrap();
    assert_eq!(names, vec!["test.txt"]);
    assert!(files["test.txt"].is_empty());
}

#[test]
fn test_fix_epub_preserves_percent_encoded_images_and_strips_percent_encoded_body_id() {
    let tmp = tempdir().unwrap();
    let book = tmp.path().join("encoded.epub");

    let file = File::create(&book).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    zip.start_file("mimetype", stored).unwrap();
    zip.write_all(b"application/epub+zip").unwrap();
    zip.start_file("META-INF/container.xml", deflated).unwrap();
    zip.write_all(CONTAINER.as_bytes()).unwrap();
    zip.start_file("OEBPS/content.opf", deflated).unwrap();
    zip.write_all(
        OPF_TEMPLATE
            .replace("{LANG}", "<dc:language>en</dc:language>")
            .as_bytes(),
    )
    .unwrap();
    zip.start_file("OEBPS/toc.xhtml", deflated).unwrap();
    zip.write_all(
        br#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><body>
<a href="chapter%201.xhtml#chap1-body">Ch1</a>
</body></html>"#,
    )
    .unwrap();
    zip.start_file("OEBPS/chapter 1.xhtml", deflated).unwrap();
    zip.write_all(
        br#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><body id="chap1-body">
<img src="images/my%20pic.png" alt="ok"/>
</body></html>"#,
    )
    .unwrap();
    zip.start_file("OEBPS/images/my pic.png", deflated).unwrap();
    zip.write_all(b"\x89PNG\r\n\x1a\n").unwrap();
    zip.finish().unwrap();

    fix_epub(&book, true, None, "en").unwrap();

    let toc = read_entry(&book, "OEBPS/toc.xhtml");
    let ch1 = read_entry(&book, "OEBPS/chapter 1.xhtml");
    assert!(
        ch1.contains("images/my%20pic.png"),
        "valid percent-encoded img must not be deleted: {}",
        ch1
    );
    assert!(
        toc.contains(r#"href="chapter%201.xhtml""#),
        "percent-encoded body-id fragment should be stripped: {}",
        toc
    );
}

#[test]
fn test_fix_encoding_handles_utf8_bom_with_xml_declaration() {
    let tmp = tempdir().unwrap();
    let book = tmp.path().join("bom.epub");

    let file = File::create(&book).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    zip.start_file("mimetype", stored).unwrap();
    zip.write_all(b"application/epub+zip").unwrap();
    zip.start_file("META-INF/container.xml", deflated).unwrap();
    zip.write_all(CONTAINER.as_bytes()).unwrap();
    zip.start_file("OEBPS/content.opf", deflated).unwrap();
    zip.write_all(
        OPF_TEMPLATE
            .replace("{LANG}", "<dc:language>en</dc:language>")
            .as_bytes(),
    )
    .unwrap();
    zip.start_file("OEBPS/chapter1.xhtml", deflated).unwrap();
    zip.write_all(
        "\u{FEFF}<?xml version=\"1.0\"?><html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>Café</p></body></html>"
            .as_bytes(),
    )
    .unwrap();
    zip.finish().unwrap();

    fix_epub(&book, true, None, "en").unwrap();

    let ch1 = read_entry(&book, "OEBPS/chapter1.xhtml");
    assert_eq!(
        ch1.matches("<?xml").count(),
        1,
        "must not produce duplicate XML declaration: {}",
        ch1
    );
    assert!(ch1.contains("utf-8"), "declaration should specify utf-8: {}", ch1);
    roxmltree::Document::parse(&ch1).expect("output XHTML must parse as valid XML");
}

#[test]
fn test_fix_stray_images_keeps_entity_escaped_src() {
    let tmp = tempdir().unwrap();
    let book = tmp.path().join("amp.epub");

    let file = File::create(&book).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    zip.start_file("mimetype", stored).unwrap();
    zip.write_all(b"application/epub+zip").unwrap();
    zip.start_file("META-INF/container.xml", deflated).unwrap();
    zip.write_all(CONTAINER.as_bytes()).unwrap();
    zip.start_file("OEBPS/content.opf", deflated).unwrap();
    zip.write_all(
        OPF_TEMPLATE
            .replace("{LANG}", "<dc:language>en</dc:language>")
            .as_bytes(),
    )
    .unwrap();
    zip.start_file("OEBPS/toc.xhtml", deflated).unwrap();
    zip.write_all(
        br#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><body>
<a href="a&amp;b.xhtml#chap1-body">Ch1</a>
</body></html>"#,
    )
    .unwrap();
    zip.start_file("OEBPS/a&b.xhtml", deflated).unwrap();
    zip.write_all(
        br#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><body id="chap1-body">
<img src="images/a&amp;b.png" alt="ok"/>
</body></html>"#,
    )
    .unwrap();
    zip.start_file("OEBPS/images/a&b.png", deflated).unwrap();
    zip.write_all(b"\x89PNG\r\n\x1a\n").unwrap();
    zip.finish().unwrap();

    fix_epub(&book, true, None, "en").unwrap();

    let toc = read_entry(&book, "OEBPS/toc.xhtml");
    let ch1 = read_entry(&book, "OEBPS/a&b.xhtml");
    assert!(ch1.contains("images/a&amp;b.png"), "a&amp;b.png removed: {}", ch1);
    assert!(
        toc.contains(r#"href="a&amp;b.xhtml""#),
        "entity-escaped body-id fragment should be stripped: {}",
        toc
    );
}

#[test]
fn test_decode_text_and_fix_encoding_utf16_and_windows_1251() {
    let tmp = tempdir().unwrap();
    let book = tmp.path().join("encodings.epub");

    let file = File::create(&book).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    zip.start_file("mimetype", stored).unwrap();
    zip.write_all(b"application/epub+zip").unwrap();
    zip.start_file("META-INF/container.xml", deflated).unwrap();
    zip.write_all(CONTAINER.as_bytes()).unwrap();
    zip.start_file("OEBPS/content.opf", deflated).unwrap();
    zip.write_all(
        OPF_TEMPLATE
            .replace("{LANG}", "<dc:language>en</dc:language>")
            .as_bytes(),
    )
    .unwrap();

    let ch1_str = "<?xml version=\"1.0\" encoding=\"utf-16\"?><html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>Привет UTF16</p></body></html>";
    let mut utf16_bytes = vec![0xFFu8, 0xFEu8];
    for u in ch1_str.encode_utf16() {
        utf16_bytes.extend_from_slice(&u.to_le_bytes());
    }
    zip.start_file("OEBPS/ch1.xhtml", deflated).unwrap();
    zip.write_all(&utf16_bytes).unwrap();

    let mut win1251_bytes =
        b"<?xml version=\"1.0\" encoding=\"windows-1251\"?>\n<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>"
            .to_vec();
    win1251_bytes.extend_from_slice(&[0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2]);
    win1251_bytes.extend_from_slice(b"</p></body></html>");
    zip.start_file("OEBPS/ch2.xhtml", deflated).unwrap();
    zip.write_all(&win1251_bytes).unwrap();
    zip.finish().unwrap();

    fix_epub(&book, true, None, "en").unwrap();

    let ch1 = read_entry(&book, "OEBPS/ch1.xhtml");
    assert!(ch1.contains("Привет UTF16"), "UTF-16 text garbled: {}", ch1);
    assert_eq!(ch1.matches("<?xml").count(), 1, "duplicate XML decl: {}", ch1);
    assert!(
        ch1.contains(r#"encoding="utf-8""#),
        "UTF-16 decl not normalized: {}",
        ch1
    );
    roxmltree::Document::parse(&ch1).expect("UTF-16 converted output must parse cleanly");

    let ch2 = read_entry(&book, "OEBPS/ch2.xhtml");
    assert!(ch2.contains("Привет"), "windows-1251 text garbled: {}", ch2);
    assert!(
        ch2.contains(r#"encoding="utf-8""#),
        "windows-1251 decl not normalized: {}",
        ch2
    );
    roxmltree::Document::parse(&ch2).expect("windows-1251 converted output must parse cleanly");

    let second = fix_epub(&book, true, None, "en").unwrap();
    assert!(second.is_empty(), "re-running fix_epub must be a no-op: {:?}", second);
}
