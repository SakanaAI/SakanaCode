//! The images a paste names.
//!
//! A terminal hands over a dropped file by pasting its path, and each has its
//! own way to write one: as it is, escaped or quoted for a shell, or as a
//! `file://` URL.

use std::path::{Path, PathBuf};

use reqwest::Url;
use sakanacode_core::attachments;
use sakanacode_core::protocol::Attachment;

// The types `core` takes from a tool (`tools::media::validate`).
const IMAGE_MIMES: [&str; 3] = ["image/png", "image/jpeg", "image/webp"];
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// The images `text` names, in order.
///
/// Empty unless `text` is nothing but absolute paths, each to a file
/// [`attachable_image`] accepts.
pub(super) fn named_images(text: &str) -> Vec<Attachment> {
    let mut images = Vec::new();
    for line in text.lines() {
        let found = readings(line, !cfg!(windows))
            .iter()
            .find_map(|paths| paths.iter().map(|path| attachable_image(path)).collect());
        let Some(found): Option<Vec<_>> = found else {
            return Vec::new();
        };
        images.extend(found);
    }
    images
}

/// The lists of paths `line` can mean, likeliest first: one path as it is,
/// spaces included, or the words a shell would split it into.
fn readings(line: &str, escapes: bool) -> Vec<Vec<PathBuf>> {
    // ASCII only: other whitespace, such as the U+202F in the name of a macOS
    // screenshot, belongs to the path.
    let whole = vec![line.trim_ascii().to_string()];
    let words = shell_words(line, escapes).filter(|words| *words != whole);
    [Some(whole), words]
        .into_iter()
        .flatten()
        .filter_map(|names| names.iter().map(|name| absolute_path(name)).collect())
        .collect()
}

/// `line` split at ASCII whitespace outside quotes, with the quotes removed,
/// and the backslashes too when they are `escapes`. `None` when a quote or an
/// escape is left open.
fn shell_words(line: &str, escapes: bool) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            _ if quote == Some(c) => quote = None,
            '\'' | '"' if quote.is_none() => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            '\\' if escapes && quote != Some('\'') => {
                word.get_or_insert_default().push(chars.next()?);
            }
            _ if quote.is_none() && c.is_ascii_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    quote.is_none().then_some(words)
}

/// The absolute path `name` stands for: itself, or the path of a `file://`
/// URL on this machine. `None` for a relative path.
fn absolute_path(name: &str) -> Option<PathBuf> {
    let path = if name.starts_with("file://") {
        // Parsing drops a `localhost` host. A `?` or `#` is one the terminal
        // left unencoded, and the path would stop short of it.
        let url = Url::parse(name).ok()?;
        if url.has_host() || url.query().is_some() || url.fragment().is_some() {
            return None;
        }
        url.to_file_path().ok()?
    } else {
        PathBuf::from(name)
    };
    // A relative path is more often a file to work on than a picture to look
    // at, so it stays text. An attachment names its file in UTF-8.
    (path.is_absolute() && path.to_str().is_some()).then_some(path)
}

/// Describe the file at `path` when it is a PNG, JPEG or WebP image by its
/// content, of at most [`MAX_IMAGE_BYTES`].
fn attachable_image(path: &Path) -> Option<Attachment> {
    // The size first: describing a file reads all of it.
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_IMAGE_BYTES {
        return None;
    }
    attachments::inspect(path)
        .ok()
        .filter(|file| IMAGE_MIMES.contains(&file.mime.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
    const JPEG: &[u8] = b"\xff\xd8\xff\xe0";
    const WEBP: &[u8] = b"RIFF\x04\0\0\0WEBPVP8 ";
    const SHOT: &str = "Screen Shot at 9.41.00\u{202f}PM.png";

    /// A folder of images, and of files that are none.
    fn folder() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in [
            (SHOT, PNG),
            ("b.jpg", JPEG),
            ("c.webp", WEBP),
            ("Bob's.png", PNG),
            ("png.txt", PNG),
            ("text.png", b"just text"),
            ("d.gif", b"GIF89a"),
        ] {
            std::fs::write(dir.path().join(name), content).unwrap();
        }
        dir
    }

    /// The names of the images `text` attaches.
    fn names(text: &str) -> Vec<String> {
        let images = named_images(text).into_iter();
        images.map(|image| image.name).collect()
    }

    #[test]
    fn every_form_a_terminal_pastes_names_the_image() {
        let folder = folder();
        let dir = folder.path().display().to_string();
        let url = Url::from_directory_path(folder.path()).unwrap();
        let on_localhost = url.as_str().replacen("file://", "file://localhost", 1);
        let encoded = "Screen%20Shot%20at%209.41.00%E2%80%AFPM.png";
        let mut cases = vec![
            (format!("{dir}/{SHOT}"), vec![SHOT]),
            (format!("  {dir}/{SHOT} \n"), vec![SHOT]),
            (format!("'{dir}/{SHOT}'"), vec![SHOT]),
            (format!("\"{dir}/{SHOT}\" "), vec![SHOT]),
            (format!("{url}{encoded}"), vec![SHOT]),
            (format!("{on_localhost}{encoded}"), vec![SHOT]),
            (format!("{dir}/Bob's.png"), vec!["Bob's.png"]),
            (format!("{dir}/png.txt"), vec!["png.txt"]),
            (format!("{dir}/c.webp {dir}/b.jpg"), vec!["c.webp", "b.jpg"]),
            (
                format!("'{dir}/{SHOT}'\t{dir}/b.jpg {url}c.webp"),
                vec![SHOT, "b.jpg", "c.webp"],
            ),
            (
                format!("{dir}/{SHOT}\n\n{dir}/b.jpg\n"),
                vec![SHOT, "b.jpg"],
            ),
        ];
        if cfg!(unix) {
            let escaped = SHOT.replace(' ', "\\ ");
            cases.push((format!("{dir}/{escaped}"), vec![SHOT]));
            cases.push((format!("{dir}/{escaped} {dir}/b.jpg "), vec![SHOT, "b.jpg"]));
            cases.push((format!("'{dir}/Bob'\\''s.png'"), vec!["Bob's.png"]));
        }
        for (text, expected) in cases {
            assert_eq!(names(&text), expected, "{text:?}");
        }
    }

    #[test]
    fn anything_else_names_no_image() {
        let folder = folder();
        let dir = folder.path().display().to_string();
        let mut cases = vec![
            String::new(),
            " \n".to_string(),
            dir.clone(),
            format!("{dir}/missing.png"),
            format!("{dir}/text.png"),
            format!("{dir}/d.gif"),
            format!("look at {dir}/b.jpg"),
            format!("{dir}/b.jpg {dir}/text.png"),
            format!("{dir}/b.jpg\nand more"),
            format!("'{dir}/b.jpg"),
            format!("{dir}/b.jpg\\"),
            format!("file://example.com{dir}/b.jpg"),
            format!("file://{dir}/b.jpg#1"),
            format!("https://example.com{dir}/b.jpg"),
        ];
        if cfg!(unix) {
            cases.push("/dev/zero".to_string());
        }
        for text in cases {
            assert_eq!(names(&text), [""; 0], "{text:?}");
        }
    }

    /// Only a path from the root can be an image: one copied out of a
    /// project stays the text it was.
    #[test]
    fn a_relative_path_is_no_reading() {
        for line in [
            "b.jpg",
            "./b.jpg",
            "shots/b.jpg",
            "~/b.jpg",
            "'shots/b c.jpg'",
        ] {
            assert!(readings(line, true).is_empty(), "{line:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_url_whose_path_is_not_utf8_is_no_path() {
        assert_eq!(absolute_path("file:///a/%ff.png"), None);
        assert_eq!(
            absolute_path("file:///a/%E7%94%BB.png"),
            Some(PathBuf::from("/a/画.png"))
        );
    }

    #[test]
    fn an_image_over_the_size_limit_is_not_accepted() {
        let folder = folder();
        let path = folder.path().join("b.jpg");
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        let text = path.display().to_string();
        file.set_len(MAX_IMAGE_BYTES).unwrap();
        assert_eq!(names(&text), ["b.jpg"]);
        file.set_len(MAX_IMAGE_BYTES + 1).unwrap();
        assert_eq!(names(&text), [""; 0]);
    }

    /// On Windows a backslash separates directories.
    #[test]
    fn a_backslash_is_kept_where_it_is_no_escape() {
        let line = r#""C:\My Pics\a.png" C:\b.png"#;
        assert_eq!(
            shell_words(line, false).unwrap(),
            [r"C:\My Pics\a.png", r"C:\b.png"]
        );
        assert_eq!(shell_words(r"a\ b.png", true).unwrap(), ["a b.png"]);
    }
}
