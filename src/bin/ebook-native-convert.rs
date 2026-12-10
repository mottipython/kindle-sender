//! Converts one ebook to EPUB with the built-in converters only, for use in scripts
//! and containers that have no calibre.
//!
//! usage: ebook-native-convert SRC DEST.epub

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [src, dest] = args.as_slice() else {
        eprintln!("usage: ebook-native-convert SRC DEST.epub");
        return ExitCode::from(2);
    };
    let src = Path::new(src);
    let ext = format!(
        ".{}",
        src.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase()
    );
    match kindle_sender::native::convert(src, Path::new(dest), &ext) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{}: {}", src.display(), e);
            ExitCode::FAILURE
        }
    }
}
