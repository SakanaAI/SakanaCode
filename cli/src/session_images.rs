//! Images from the clipboard, which get a file of the session that they were
//! pasted in.
//!
//! The files are in `<cwd>/.sakana/sessions/<id>.images/`, which the core
//! removes and relocates with every other `<id>.*` entry. A message names them
//! relative to the workspace: such a path has no space to split it, and it
//! holds after the session is relocated.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result};
use sakanacode_core::transcript::{is_valid_session_id, new_session_id, sessions_dir};

use crate::agent_image::AgentImage;

/// What the name of a session's folder of images has after the id.
const DIR_SUFFIX: &str = ".images";

/// How many hex digits of an image's SHA-256 name its file.
const NAME_DIGITS: usize = 16;

/// A pasted image and the path its file gets when a message names it.
#[derive(Clone, Debug)]
pub struct SessionImage {
    path: String,
    image: AgentImage,
}

impl SessionImage {
    /// Give `image` its path in the session `session_id`.
    ///
    /// Nothing is written. The same image gets the same path.
    pub fn new(session_id: &str, image: AgentImage) -> Self {
        let name = &image.sha256()[..NAME_DIGITS];
        Self {
            path: format!("{}/{name}.png", dir(session_id)),
            image,
        }
    }

    /// The path of the file, relative to the workspace.
    pub fn path(&self) -> &str {
        &self.path
    }
}

/// The folder of a session's images, relative to the workspace.
fn dir(session_id: &str) -> String {
    let sessions = sessions_dir(Path::new(""));
    format!("{}/{session_id}{DIR_SUFFIX}", sessions.display())
}

/// Write the files of `images` in the workspace `cwd`.
///
/// A file that already holds its image stays as it is.
///
/// # Errors
///
/// When a file cannot be written. The files that this call put at new paths
/// are gone again, and a path that was there before stays.
pub fn save(cwd: &Path, images: &[&SessionImage]) -> Result<()> {
    let mut added = Vec::new();
    let saved = images.iter().try_for_each(|image| {
        let file = cwd.join(&image.path);
        let bytes = image.image.bytes();
        if fs::read(&file).is_ok_and(|there| there == bytes) {
            return Ok(());
        }
        // The read follows a link, so it does not find one that leads nowhere.
        let before = fs::symlink_metadata(&file);
        write_whole(&file, bytes).with_context(|| format!("write {}", image.path))?;
        if before.is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
            added.push(file);
        }
        Ok(())
    });
    if saved.is_err() {
        for file in &added {
            let _ = fs::remove_file(file);
        }
        // The folder goes only when nothing else is in it.
        for image in images {
            if let Some(dir) = cwd.join(&image.path).parent() {
                let _ = fs::remove_dir(dir);
            }
        }
    }
    saved
}

/// Write `file` under a name of its own and rename it into place, so that
/// nobody sees half of it.
fn write_whole(file: &Path, bytes: &[u8]) -> Result<()> {
    fs::create_dir_all(file.parent().context("the path has no folder")?)?;
    let partial = file.with_extension(format!("{}.partial", new_session_id()));
    let written = fs::File::create_new(&partial)
        .and_then(|mut out| {
            out.write_all(bytes)?;
            out.sync_all()
        })
        .and_then(|()| fs::rename(&partial, file));
    if written.is_err() {
        let _ = fs::remove_file(&partial);
    }
    Ok(written?)
}

/// Give the `text` of a forked message its own copies of the images it names.
///
/// The images can be those of any session in the workspace `cwd`. The copies
/// go to the session `id`, and `text` names them instead. A copy that is there
/// already is not made again.
///
/// # Errors
///
/// When the images of a session cannot be listed, or one that `text` names
/// cannot be copied.
pub fn fork(cwd: &Path, id: &str, text: &mut String) -> Result<()> {
    let to = dir(id);
    for from in dirs_named_in(text) {
        let folder = cwd.join(&from);
        // Without its files there is nothing to point the text at. A symlink in
        // its place is not followed: a repository can bring one that leads to
        // private files, and a text that names them.
        if !fs::symlink_metadata(&folder).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let mut copies = Vec::new();
        // Each file is looked for in the text, since nothing in a sentence says
        // where a path ends. What else is in the folder, such as the file of a
        // write that was cut off, stays behind.
        for image in fs::read_dir(&folder).with_context(|| format!("read {from}"))? {
            let image = image?;
            let name = image.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let path = format!("{from}/{name}");
            if text.contains(&path) && image.file_type()?.is_file() {
                let copy = format!("{to}/{name}");
                let file = cwd.join(&copy);
                // The folder is new with the fork and the name tells the
                // content, so a file there is a copy that this fork has made.
                if !fs::symlink_metadata(&file).is_ok_and(|meta| meta.is_file()) {
                    fs::create_dir_all(cwd.join(&to))?;
                    copy_regular(&image.path(), &file).with_context(|| format!("copy {path}"))?;
                }
                copies.push((path, copy));
            }
        }
        for (path, copy) in copies {
            *text = text.replace(&path, &copy);
        }
    }
    Ok(())
}

/// Copy the regular file `from` to `to`, with its permissions.
///
/// A `to` that exists is an error. On Unix so is a symlink in place of `from`,
/// like anything else that is no regular file.
fn copy_regular(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let mut options = fs::File::options();
    options.read(true);
    // Another process may have swapped the file since it was listed. Without
    // `O_NONBLOCK`, a FIFO would make the open wait for a writer.
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let mut from = options.open(from)?;
    let meta = from.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it is not a regular file",
        ));
    }
    let mut options = fs::File::options();
    options.write(true).create_new(true);
    // Whoever opens the copy before its permissions are set could read all of
    // it later, so it starts with the mode of the source, less the umask.
    #[cfg(unix)]
    options.mode(meta.mode());
    let mut to = options.open(to)?;
    to.set_permissions(meta.permissions())?;
    io::copy(&mut from, &mut to).map(drop)
}

/// The folders of session images that `text` names, relative to the workspace.
fn dirs_named_in(text: &str) -> BTreeSet<String> {
    let sessions = format!("{}/", sessions_dir(Path::new("")).display());
    text.split(&sessions)
        .skip(1)
        .filter_map(|rest| rest.split_once(DIR_SUFFIX))
        .filter(|(id, _)| is_valid_session_id(id))
        .map(|(id, _)| dir(id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_image::fixture;

    /// `bytes` as an image of the session `s`.
    fn image(bytes: Vec<u8>) -> SessionImage {
        SessionImage::new("s", AgentImage::new(bytes).unwrap())
    }

    #[test]
    fn a_path_is_told_by_the_session_and_the_content() {
        let path = image(fixture::png("a")).path().to_owned();
        let name = path.strip_prefix(".sakana/sessions/s.images/");
        let digits = name.unwrap().strip_suffix(".png").unwrap();
        assert!(digits.len() == 16 && digits.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(image(fixture::png("a")).path(), path);
        assert_ne!(image(fixture::png("b")).path(), path);
    }

    /// An earlier message may name a file that is there already, so it stays
    /// when a later image cannot be written, also when its bytes were changed.
    #[test]
    fn a_failed_save_leaves_the_files_that_were_there_before() {
        let [a, b, c] = ["a", "b", "c"].map(|tag| image(fixture::png(tag)));
        for changed in [false, true] {
            let ws = tempfile::tempdir().unwrap();
            save(ws.path(), &[&a]).unwrap();
            if changed {
                fs::write(ws.path().join(a.path()), "changed").unwrap();
            }
            fs::create_dir(ws.path().join(c.path())).unwrap();
            assert!(save(ws.path(), &[&a, &b, &c]).is_err());
            assert!(ws.path().join(a.path()).is_file(), "changed: {changed}");
            assert!(!ws.path().join(b.path()).exists());

            fs::remove_dir(ws.path().join(c.path())).unwrap();
            save(ws.path(), &[&a, &b, &c]).unwrap();
            let folder = ws.path().join(a.path());
            let names = fs::read_dir(folder.parent().unwrap()).unwrap();
            assert_eq!(names.count(), 3, "no file of a write is left");
        }
    }

    /// The image takes the place of the link, and an earlier message may name
    /// that path.
    #[cfg(unix)]
    #[test]
    fn a_failed_save_leaves_a_path_that_was_a_dangling_link() {
        let ws = tempfile::tempdir().unwrap();
        let [a, b] = ["a", "b"].map(|tag| image(fixture::png(tag)));
        let link = ws.path().join(a.path());
        fs::create_dir_all(ws.path().join(b.path())).unwrap();
        std::os::unix::fs::symlink("nowhere", &link).unwrap();

        assert!(save(ws.path(), &[&a, &b]).is_err());
        assert!(fs::symlink_metadata(&link).is_ok(), "the path is gone");
        assert_eq!(fs::read(&link).unwrap(), fixture::png("a"));
    }

    /// Only a file is taken for the copy that an earlier message got.
    #[test]
    fn a_fork_fails_when_something_else_has_the_place_of_a_copy() {
        let ws = tempfile::tempdir().unwrap();
        let a = image(fixture::png("a"));
        save(ws.path(), &[&a]).unwrap();
        let copy = a.path().replace("/s.images/", "/t.images/");
        fs::create_dir_all(ws.path().join(copy)).unwrap();

        let error = fork(ws.path(), "t", &mut a.path().to_owned()).unwrap_err();
        assert!(format!("{error:#}").contains(a.path()), "{error:#}");
    }

    #[cfg(unix)]
    #[test]
    fn only_a_regular_file_is_copied_and_it_keeps_its_permissions() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let ws = tempfile::tempdir().unwrap();
        let [file, link, folder, copy] =
            ["file", "link", "folder", "copy"].map(|name| ws.path().join(name));
        fs::write(&file, "private").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&file, &link).unwrap();
        fs::create_dir(&folder).unwrap();
        for other in [link, folder] {
            assert!(copy_regular(&other, &copy).is_err(), "{other:?}");
            assert!(!copy.exists(), "{other:?}");
        }

        copy_regular(&file, &copy).unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"private");
        let mode = fs::metadata(&copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
