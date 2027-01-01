//! Manage the Markdown profiles read by the persona-memory middleware.
//!
//! The Wasm middleware can read `~/.sakana/persona.md` but cannot write it.
//! This host-side helper is the supported writer for the shared profile. It
//! also edits the workspace `PERSONA.md` for users who prefer the terminal
//! over the slash commands.

use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_PROFILE_BYTES: usize = 16 * 1024;
const TEMPLATE: &str = "# Persona and long-term memory\n\n## Persona\n\n<!-- Stable response style and collaboration preferences. -->\n\n## Memory\n\n<!-- Durable notes saved only at your explicit request. -->\n";
const USAGE: &str =
    "usage: persona-memory-manage [-h] [--scope {global,project}] {show,edit,remember,clear} ...";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Global,
    Project,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Show,
    Edit,
    Remember(String),
    Clear { yes: bool },
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let (scope, action) = parse_args(&args)?;
    let home = home_dir()?;
    let cwd = env::current_dir()
        .map_err(|error| format!("cannot determine the current directory: {error}"))?;
    let path = profile_path(scope, &home, &cwd);
    let private = scope == Scope::Global;
    if private {
        warn_custom_home(&home);
    }

    match action {
        Action::Show => show(&path)?,
        Action::Edit => edit(&path, private)?,
        Action::Remember(text) => remember(&path, &text, private)?,
        Action::Clear { yes } => clear(&path, yes)?,
    }
    Ok(())
}

fn home_dir() -> Result<PathBuf, String> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".to_string())
}

fn profile_path(scope: Scope, home: &Path, cwd: &Path) -> PathBuf {
    match scope {
        Scope::Global => home.join(".sakana").join("persona.md"),
        Scope::Project => cwd.join("PERSONA.md"),
    }
}

fn parse_args(args: &[String]) -> Result<(Scope, Action), String> {
    let mut scope = Scope::Project;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            "--scope" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--scope requires a value".to_string())?;
                scope = parse_scope(value)?;
            }
            _ if arg.starts_with("--scope=") => {
                scope = parse_scope(&arg["--scope=".len()..])?;
            }
            _ if arg.starts_with('-') => {
                return Err(format!("unknown option: {arg}\n\n{USAGE}"));
            }
            _ => break,
        }
        index += 1;
    }

    let command = args
        .get(index)
        .ok_or_else(|| format!("missing command\n\n{USAGE}"))?;
    let rest = &args[index + 1..];
    let action = match command.as_str() {
        "show" => {
            reject_args(rest)?;
            Action::Show
        }
        "edit" => {
            reject_args(rest)?;
            Action::Edit
        }
        "remember" => {
            let text = rest.join(" ");
            if text.trim().is_empty() {
                return Err("memory text must not be empty".to_string());
            }
            Action::Remember(text)
        }
        "clear" => {
            let mut yes = false;
            for arg in rest {
                match arg.as_str() {
                    "--yes" => yes = true,
                    _ => return Err(format!("unknown option for clear: {arg}")),
                }
            }
            Action::Clear { yes }
        }
        other => return Err(format!("unknown command: {other}\n\n{USAGE}")),
    };
    Ok((scope, action))
}

fn parse_scope(value: &str) -> Result<Scope, String> {
    match value {
        "global" => Ok(Scope::Global),
        "project" => Ok(Scope::Project),
        other => Err(format!("unknown scope: {other}")),
    }
}

fn reject_args(args: &[String]) -> Result<(), String> {
    match args.first() {
        Some(arg) => Err(format!("unexpected argument: {arg}")),
        None => Ok(()),
    }
}

fn warn_custom_home(home: &Path) {
    let Some(custom) = env::var_os("SAKANA_HOME") else {
        return;
    };
    let mut configured = PathBuf::from(custom);
    if let Ok(relative) = configured.strip_prefix("~") {
        configured = home.join(relative);
    }
    let expected = home.join(".sakana");
    let configured = configured.canonicalize().unwrap_or(configured);
    let expected = expected.canonicalize().unwrap_or(expected);
    if configured != expected {
        eprintln!(
            "Warning: this plugin reads the default ~/.sakana path; a custom SAKANA_HOME is not exposed to middleware."
        );
    }
}

fn show(path: &Path) -> Result<(), String> {
    let content =
        read_profile(path).map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
    if content.is_empty() {
        println!("No saved profile at {}", path.display());
        return Ok(());
    }
    print!("{content}");
    if !content.ends_with('\n') {
        println!();
    }
    Ok(())
}

fn edit(path: &Path, private: bool) -> Result<(), String> {
    if is_symlink(path) {
        return Err(format!(
            "Cannot edit {}: refusing to edit symlink",
            path.display()
        ));
    }
    if !path.exists() {
        atomic_write(path, TEMPLATE, private)
            .map_err(|error| format!("Cannot edit {}: {error}", path.display()))?;
    }

    let editor = env::var("VISUAL")
        .or_else(|_| env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".to_string());
    let mut parts = editor.split_whitespace();
    let program = parts
        .next()
        .ok_or_else(|| "Cannot edit: VISUAL/EDITOR is empty".to_string())?;
    let status = Command::new(program)
        .args(parts)
        .arg(path)
        .status()
        .map_err(|error| format!("Cannot edit {}: {error}", path.display()))?;
    if !status.success() {
        let code = status.code().unwrap_or(-1);
        return Err(format!(
            "Cannot edit {}: editor exited with status {code}",
            path.display()
        ));
    }
    if is_symlink(path) {
        return Err(format!(
            "Cannot edit {}: refusing to keep symlink",
            path.display()
        ));
    }
    let content = fs::read_to_string(path)
        .map_err(|error| format!("Cannot edit {}: {error}", path.display()))?;
    validate_size(content.as_bytes())
        .map_err(|error| format!("Cannot edit {}: {error}", path.display()))?;
    if private {
        set_mode(path, 0o600)
            .map_err(|error| format!("Cannot edit {}: {error}", path.display()))?;
    }
    println!("Updated {}", path.display());
    Ok(())
}

fn remember(path: &Path, text: &str, private: bool) -> Result<(), String> {
    let current =
        read_profile(path).map_err(|error| format!("Cannot update {}: {error}", path.display()))?;
    let updated = append_memory(&current, text);
    if updated == current {
        println!("That note is already present.");
        return Ok(());
    }
    atomic_write(path, &updated, private)
        .map_err(|error| format!("Cannot update {}: {error}", path.display()))?;
    println!("Saved memory to {}", path.display());
    Ok(())
}

fn clear(path: &Path, yes: bool) -> Result<(), String> {
    if !yes {
        print!("Delete the saved profile at {}? [y/N] ", path.display());
        io::stdout()
            .flush()
            .map_err(|error| format!("Cannot clear {}: {error}", path.display()))?;
        let mut answer = String::new();
        io::stdin()
            .read_line(&mut answer)
            .map_err(|error| format!("Cannot clear {}: {error}", path.display()))?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("Cancelled.");
            return Ok(());
        }
    }
    if is_symlink(path) {
        return Err(format!(
            "Cannot clear {}: refusing to remove symlink",
            path.display()
        ));
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!("Cannot clear {}: {error}", path.display()));
        }
    }
    println!("Cleared {}", path.display());
    Ok(())
}

fn read_profile(path: &Path) -> io::Result<String> {
    if is_symlink(path) {
        return Err(io::Error::other(format!(
            "refusing to read symlink: {}",
            path.display()
        )));
    }
    match fs::read(path) {
        Ok(bytes) => {
            validate_size(&bytes)?;
            String::from_utf8(bytes).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "profile is not valid UTF-8")
            })
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error),
    }
}

fn atomic_write(path: &Path, content: &str, private: bool) -> io::Result<()> {
    if is_symlink(path) {
        return Err(io::Error::other(format!(
            "refusing to replace symlink: {}",
            path.display()
        )));
    }
    let bytes = content.as_bytes();
    validate_size(bytes)?;

    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no parent directory", path.display()),
        )
    })?;
    let parent_existed = parent.exists();
    fs::create_dir_all(parent)?;
    if private && !parent_existed {
        set_mode(parent, 0o700)?;
    }

    let mode = if private {
        0o600
    } else {
        fs::metadata(path)
            .map(|metadata| mode_of(&metadata))
            .unwrap_or(0o600)
    };
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no file name", path.display()),
        )
    })?;

    let (temp_path, mut file) = create_temp_file(parent, file_name, mode)?;
    let result = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

fn create_temp_file(parent: &Path, file_name: &OsStr, mode: u32) -> io::Result<(PathBuf, File)> {
    for attempt in 0..100 {
        let name = format!(
            ".{}.{}.{}",
            file_name.to_string_lossy(),
            std::process::id(),
            attempt
        );
        let path = parent.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => {
                if let Err(error) = set_file_mode(&file, mode) {
                    let _ = fs::remove_file(&path);
                    return Err(error);
                }
                return Ok((path, file));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("could not create a temporary file"))
}

fn validate_size(bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_PROFILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("profile would exceed {MAX_PROFILE_BYTES} bytes; shorten it before saving"),
        ));
    }
    Ok(())
}

fn append_memory(markdown: &str, text: &str) -> String {
    let text = text.trim();
    debug_assert!(!text.is_empty());
    let markdown = if markdown.trim().is_empty() {
        TEMPLATE
    } else {
        markdown
    };
    let trimmed = markdown.trim_end();
    let mut lines: Vec<String> = trimmed.lines().map(str::to_string).collect();

    let entry_lines: Vec<&str> = text.lines().collect();
    let mut entry = format!("- {}", entry_lines[0]);
    for line in &entry_lines[1..] {
        entry.push('\n');
        entry.push_str("  ");
        entry.push_str(line);
    }

    if let Some((start, mut end)) = section_bounds(&lines, "Memory") {
        let section_text = lines[start + 1..end].join("\n");
        if section_text
            .split("\n\n")
            .any(|block| block.trim() == entry)
        {
            return finish(lines);
        }
        while end > start + 1 && lines[end - 1].trim().is_empty() {
            end -= 1;
        }
        lines.insert(end, String::new());
        lines.insert(end + 1, entry);
    } else {
        lines.push(String::new());
        lines.push("## Memory".to_string());
        lines.push(String::new());
        lines.push(entry);
    }
    finish(lines)
}

fn section_bounds(lines: &[String], title: &str) -> Option<(usize, usize)> {
    let expected = format!("## {title}");
    for (start, line) in lines.iter().enumerate() {
        if line.trim().eq_ignore_ascii_case(expected.as_str()) {
            let end = lines
                .iter()
                .enumerate()
                .skip(start + 1)
                .find(|(_, line)| is_h2(line))
                .map(|(index, _)| index)
                .unwrap_or(lines.len());
            return Some((start, end));
        }
    }
    None
}

fn is_h2(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("## ") || trimmed.starts_with("##\t")
}

fn finish(lines: Vec<String>) -> String {
    let mut result = lines.join("\n");
    while result.chars().last().is_some_and(char::is_whitespace) {
        result.pop();
    }
    result.push('\n');
    result
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
}

#[cfg(unix)]
fn mode_of(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn mode_of(_: &fs::Metadata) -> u32 {
    0o600
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_file_mode(file: &File, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_file_mode(_: &File, _: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    fn temp_dir() -> PathBuf {
        let path = env::temp_dir().join(format!(
            "persona-memory-manage-test-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn profile_paths_are_scoped_to_the_expected_roots() {
        let home = Path::new("/tmp/test-home");
        let cwd = Path::new("/tmp/test-project");
        assert_eq!(
            profile_path(Scope::Global, home, cwd),
            home.join(".sakana/persona.md")
        );
        assert_eq!(
            profile_path(Scope::Project, home, cwd),
            cwd.join("PERSONA.md")
        );
    }

    #[test]
    fn remember_adds_to_memory_without_replacing_persona() {
        let current = "# Profile\n\n## Persona\n\nUse Japanese.\n\n## Memory\n\n- Existing note.\n";
        let updated = append_memory(current, "Prefer concise explanations.");
        assert!(updated.contains("Use Japanese."));
        assert!(updated.contains("- Existing note."));
        assert!(updated.contains("- Prefer concise explanations."));
    }

    #[test]
    fn remember_is_idempotent_for_an_existing_note() {
        let current = append_memory("", "Use Japanese.");
        assert_eq!(append_memory(&current, "Use Japanese."), current);
    }

    #[test]
    fn remember_does_not_confuse_substring_with_duplicate() {
        let current = append_memory("", "Use Japanese.");
        let updated = append_memory(&current, "Use");
        assert!(updated.contains("- Use\n"));
        assert_ne!(updated, current);
    }

    #[test]
    fn append_memory_creates_the_memory_section() {
        let updated = append_memory("# Profile\n\n## Persona\n\n- Japanese.\n", "New note.");
        assert!(updated.contains("## Memory"));
        assert!(updated.contains("- New note."));
    }

    #[test]
    fn append_memory_keeps_multiline_notes() {
        let updated = append_memory("", "line one\nline two");
        assert!(updated.contains("- line one\n  line two"));
    }

    #[test]
    fn profile_size_limit_matches_the_middleware() {
        let dir = temp_dir();
        let path = dir.join("PERSONA.md");
        let oversized = "x".repeat(MAX_PROFILE_BYTES + 1);
        assert!(atomic_write(&path, &oversized, false).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn global_file_is_written_with_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir();
        let path = dir.join(".sakana/persona.md");
        atomic_write(&path, TEMPLATE, true).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn atomic_write_replaces_existing_content() {
        let dir = temp_dir();
        let path = dir.join("PERSONA.md");
        atomic_write(&path, "one", false).unwrap();
        atomic_write(&path, "two", false).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "two");
        let _ = fs::remove_dir_all(dir);
    }
}
