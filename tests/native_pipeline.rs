//! Runs real files of every built-in format through the whole pipeline with an
//! empty PATH, so calibre cannot be what makes it work.

use std::path::{Path, PathBuf};

use kindle_sender::config::Config;
use kindle_sender::native::epub_meta;
use kindle_sender::pipeline::{process_file, Status};

fn fixture(ext: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("Jules Verne - Test Book.{}", ext))
}

fn run(ext: &str) {
    std::env::set_var("PATH", "");
    let out = tempfile::tempdir().unwrap();
    let cfg = Config {
        do_send: false,
        do_cover: false,
        keep_copy: true,
        output_dir: out.path().to_string_lossy().to_string(),
        ..Default::default()
    };

    let result = process_file(fixture(ext), &cfg, |_| {}, || false);
    assert_eq!(result.status, Status::Ok, "{}: {:?}", ext, result.error);
    assert!(
        result.changes.iter().any(|c| c.contains("built-in")),
        "{}: expected the built-in converter, got {:?}",
        ext,
        result.changes
    );

    let epub = result.output.expect("kept copy");
    kindle_sender::epub_fix::validate_epub(&epub).unwrap();
    let meta = epub_meta::read(&epub).unwrap();
    assert_eq!(meta.title.as_deref(), Some("Test Book"), "{}", ext);
    assert_eq!(meta.authors, vec!["Jules Verne".to_string()], "{}", ext);

    // The text must actually be in there.
    let (_, files) = kindle_sender::epub_fix::read_all(&epub).unwrap();
    let text: String = files
        .iter()
        .filter(|(n, _)| n.ends_with(".xhtml"))
        .map(|(_, d)| String::from_utf8_lossy(d).into_owned())
        .collect();
    assert!(
        text.contains("captain") && text.contains("storm"),
        "{}: lost the book text",
        ext
    );
}

#[test]
fn mobi() {
    run("mobi");
}

#[test]
fn azw() {
    run("azw");
}

#[test]
fn azw3() {
    run("azw3");
}

#[test]
fn fb2() {
    run("fb2");
}

#[test]
fn pdf() {
    run("pdf");
}

#[test]
fn txt() {
    run("txt");
}

#[test]
fn html() {
    run("html");
}

#[test]
fn cover_can_be_replaced_without_calibre() {
    std::env::set_var("PATH", "");
    let dir = tempfile::tempdir().unwrap();
    let epub = dir.path().join("b.epub");
    kindle_sender::native::convert(&fixture("txt"), &epub, ".txt").unwrap();
    let png = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pic.png")).unwrap();
    epub_meta::set_cover(&epub, &png).unwrap();
    kindle_sender::epub_fix::validate_epub(&epub).unwrap();
    assert!(kindle_sender::ebook_tools::has_real_cover(&epub, 8));
}

#[test]
fn drm_and_garbage_are_rejected_cleanly() {
    std::env::set_var("PATH", "");
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("junk.mobi");
    std::fs::write(
        &bad,
        b"this is not a mobi file at all, just some text that is long enough to parse as nothing",
    )
    .unwrap();
    let cfg = Config {
        do_send: false,
        ..Default::default()
    };
    let r = process_file(&bad, &cfg, |_| {}, || false);
    assert_eq!(r.status, Status::Error);
}

#[test]
fn k3_k10_anchors_before_headings_stay_with_their_chapter() {
    let dir = tempfile::tempdir().unwrap();
    let html_path = dir.path().join("anchors.html");
    let epub = dir.path().join("anchors.epub");
    std::fs::write(
        &html_path,
        "<html><body><a name=\"ch1\"></a><h1>Chapter 1</h1><p>one</p><a name=\"ch2\"></a><h1>Chapter 2</h1><p>two</p><h1>Contents</h1><p><a href=\"#ch1\">Chapter 1</a> <a href=\"#ch2\">Chapter 2</a></p></body></html>",
    )
    .unwrap();

    kindle_sender::native::convert(&html_path, &epub, ".html").unwrap();
    let (_, files) = kindle_sender::epub_fix::read_all(&epub).unwrap();
    let ch1 = String::from_utf8(files["OEBPS/chapter1.xhtml"].clone()).unwrap();
    let ch2 = String::from_utf8(files["OEBPS/chapter2.xhtml"].clone()).unwrap();
    let ch3 = String::from_utf8(files["OEBPS/chapter3.xhtml"].clone()).unwrap();
    assert!(ch1.contains("id=\"ch1\""), "ch1 anchor missing from chapter1: {ch1}");
    assert!(!ch1.contains("id=\"ch2\""), "ch2 anchor leaked into chapter1: {ch1}");
    assert!(ch2.contains("id=\"ch2\""), "ch2 anchor missing from chapter2: {ch2}");
    assert!(
        ch3.contains("href=\"chapter1.xhtml#ch1\""),
        "toc link to ch1 broken: {ch3}"
    );
    assert!(
        ch3.contains("href=\"chapter2.xhtml#ch2\""),
        "toc link to ch2 broken: {ch3}"
    );
}

#[test]
fn k7_k8_k10_fb2_legacy_encoding_tables_annotations_body_title_and_inline_ids() {
    let dir = tempfile::tempdir().unwrap();
    let fb2_path = dir.path().join("book.fb2");
    let epub = dir.path().join("book.epub");

    let xml = "<?xml version=\"1.0\" encoding=\"windows-1251\"?>\
<FictionBook xmlns=\"http://www.gribuser.ru/xml/fictionbook/2.0\" xmlns:l=\"http://www.w3.org/1999/xlink\">\
<description><title-info><book-title>Книга</book-title><lang>ru</lang></title-info></description>\
<body><title><p>BODYTITLE</p></title><epigraph><p>BODYEPI</p></epigraph>\
<section><p>См. <a l:href=\"#in\">инд</a> и <a l:href=\"#tb\">таб</a></p>\
<table><tr><td>Привет</td></tr></table><annotation><p>Аннотация</p></annotation></section></body>\
<body name=\"notes\"><p>note <strong id=\"in\">inline</strong></p><table id=\"tb\"><tr><td>cell</td></tr></table></body>\
</FictionBook>";
    let (cp1251, _, _) = encoding_rs::WINDOWS_1251.encode(xml);
    std::fs::write(&fb2_path, cp1251.as_ref()).unwrap();

    kindle_sender::native::convert(&fb2_path, &epub, ".fb2").unwrap();
    let (_, files) = kindle_sender::epub_fix::read_all(&epub).unwrap();
    let ch1 = String::from_utf8(files["OEBPS/chapter1.xhtml"].clone()).unwrap();
    let ch2 = String::from_utf8(files["OEBPS/chapter2.xhtml"].clone()).unwrap();
    assert!(ch1.contains("BODYTITLE"));
    assert!(ch1.contains("BODYEPI"));
    assert!(ch1.contains("Привет"));
    assert!(ch1.contains("Аннотация"));
    assert!(ch1.contains("href=\"chapter2.xhtml#in\""));
    assert!(ch1.contains("href=\"chapter2.xhtml#tb\""));
    assert!(ch2.contains("id=\"in\""));
    assert!(ch2.contains("id=\"tb\""));
}

#[test]
fn k6_keep_copy_does_not_clobber_source_or_duplicate_filenames() {
    let d = tempfile::tempdir().unwrap();
    let txt = d.path().join("s.txt");
    std::fs::write(&txt, "Hello there, reader.").unwrap();
    let book = d.path().join("My Book.epub");
    kindle_sender::native::convert(&txt, &book, ".txt").unwrap();
    let (names, mut files) = kindle_sender::epub_fix::read_all(&book).unwrap();
    let opf = String::from_utf8(files["OEBPS/content.opf"].clone())
        .unwrap()
        .replace("<dc:language>en</dc:language>", "");
    files.insert("OEBPS/content.opf".into(), opf.into_bytes());
    kindle_sender::epub_fix::repack(&names, &files, &book).unwrap();
    let before = std::fs::read(&book).unwrap();

    let cfg = Config {
        do_send: false,
        do_cover: false,
        keep_copy: true,
        output_dir: d.path().to_string_lossy().into_owned(),
        ..Default::default()
    };
    let r = process_file(&book, &cfg, |_| {}, || false);
    assert_eq!(r.status, Status::Ok);
    assert_eq!(std::fs::read(&book).unwrap(), before, "original book overwritten");
    assert!(r.output.unwrap().exists());

    let out = d.path().join("out");
    let cfg2 = Config {
        do_send: false,
        do_cover: false,
        do_metadata: false,
        keep_copy: true,
        output_dir: out.to_string_lossy().into_owned(),
        ..Default::default()
    };
    for s in ["a", "b"] {
        std::fs::create_dir(d.path().join(s)).unwrap();
        let t = d.path().join(s).join("Book.txt");
        std::fs::write(&t, format!("text of {s} here")).unwrap();
        let r = process_file(&t, &cfg2, |_| {}, || false);
        assert_eq!(r.status, Status::Ok);
    }
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 2);
}

#[test]
fn output_names_follow_the_source() {
    use kindle_sender::pipeline::unique_output_path;
    let out = tempfile::tempdir().unwrap();
    let source = Path::new("/books/Dracula.epub");
    assert_eq!(
        unique_output_path(out.path(), source, ""),
        out.path().join("Dracula.epub")
    );
}
