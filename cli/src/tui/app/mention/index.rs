//! The workspace's paths: the walk that lists them and the ranking over them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ignore::gitignore::Gitignore;

use super::super::super::ui;

/// Directories never listed, whatever the `.gitignore` files say.
const SKIPPED_DIRS: [&str; 3] = ["node_modules", "target", "__pycache__"];

/// Ranked matches kept, the best ones.
const MAX_MATCHES: usize = 200;

/// Where a walk stops.
#[derive(Clone, Debug)]
pub(super) struct Bounds {
    /// Paths listed at most.
    pub(super) entries: usize,
    /// Directory levels listed at most.
    pub(super) depth: usize,
}

/// The files and directories a walk found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Index {
    /// Workspace-relative, `/` separated, shallowest first. A directory ends
    /// in `/`.
    pub(super) paths: Vec<String>,
    /// Whether a bound cut the walk short.
    pub(super) partial: bool,
}

/// How a path matches a query, best first.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Match {
    Name,
    NamePrefix,
    /// The path starts with a query that names a directory, `core/src/po`.
    Inside,
    Substring,
    Subsequence,
}

impl Index {
    /// List what is under `prefix`, a directory path ending in `/`, or under
    /// the whole workspace when it is empty.
    ///
    /// The prefix matches directory names in any case. When a bound cuts the
    /// walk short, the shallowest paths are the ones listed. A cancelled walk
    /// returns early with what it has. The result can name paths the session
    /// must not read.
    pub(super) fn walk(
        cwd: &Path,
        prefix: &str,
        bounds: &Bounds,
        cancelled: impl Fn() -> bool,
    ) -> Self {
        let mut level = vec![Entry::workspace(cwd)];
        for part in prefix.split_terminator('/') {
            let part = fold(part);
            level = level
                .iter()
                .flat_map(Entry::children)
                .filter(|entry| entry.is_dir() && fold(entry.name()) == part)
                .collect();
        }

        let mut index = Self::default();
        for depth in 1.. {
            let mut below = Vec::new();
            for dir in &level {
                if cancelled() {
                    return index;
                }
                for entry in dir.children() {
                    if index.paths.len() == bounds.entries {
                        index.partial = true;
                        return index;
                    }
                    index.paths.push(entry.path.clone());
                    if entry.is_dir() {
                        below.push(entry);
                    }
                }
            }
            if below.is_empty() {
                break;
            }
            if depth == bounds.depth {
                index.partial = true;
                break;
            }
            level = below;
        }
        index
    }

    /// The paths that match `query`, best first, `MAX_MATCHES` at most.
    ///
    /// They go by how they match. Among paths that match alike, the `recent`
    /// ones lead in their order, whether the index has them or not, then the
    /// shorter path. An empty query lists the recent paths, then the
    /// shallowest. A path the query already spells is left out.
    pub(super) fn rank(&self, query: &str, recent: &[&str]) -> Vec<String> {
        let needle = fold(query);
        // A recent path may be one that a partial index has missed.
        let recents = recent.iter().copied().enumerate();
        let others = self
            .paths
            .iter()
            .map(String::as_str)
            .filter(|path| !recent.contains(path))
            .map(|path| (recent.len(), path));

        let mut ranked: Vec<_> = recents
            .chain(others)
            .filter(|(_, path)| *path != query)
            .filter_map(|(age, path)| {
                let size = if needle.is_empty() {
                    path.trim_end_matches('/').matches('/').count()
                } else {
                    path.chars().count()
                };
                Some(((match_path(path, &needle)?, age, size), path))
            })
            .collect();
        ranked.sort_unstable();
        ranked
            .into_iter()
            .take(MAX_MATCHES)
            .map(|(_, path)| path.to_string())
            .collect()
    }
}

/// How `path` matches the folded `needle`, if it does.
fn match_path(path: &str, needle: &str) -> Option<Match> {
    // Every match is a subsequence, and most paths are not one. Rule those
    // out before paying for the folded copy.
    let mut left = needle.chars().peekable();
    for c in ui::fold(path) {
        left.next_if_eq(&c);
    }
    if left.peek().is_some() {
        return None;
    }
    let path = fold(path);
    let name = path.trim_end_matches('/').rsplit('/').next()?;
    Some(if name == needle {
        Match::Name
    } else if name.starts_with(needle) {
        Match::NamePrefix
    } else if needle.contains('/') && path.starts_with(needle) {
        Match::Inside
    } else if path.contains(needle) {
        Match::Substring
    } else {
        Match::Subsequence
    })
}

fn fold(text: &str) -> String {
    ui::fold(text).collect()
}

/// A file or directory the walk came to.
struct Entry {
    at: PathBuf,
    /// Its path in the index; empty for the workspace itself.
    path: String,
    /// The `.gitignore` files of the directories above it.
    rules: Option<Arc<Rules>>,
}

impl Entry {
    /// The workspace, under the `.gitignore` files its repository has above
    /// it. Outside a repository nothing above the workspace applies.
    fn workspace(cwd: &Path) -> Self {
        let top = cwd
            .ancestors()
            .position(|dir| dir.join(".git").exists())
            .unwrap_or(0);
        let mut above: Vec<_> = cwd.ancestors().skip(1).take(top).collect();
        above.reverse();
        let rules = above.into_iter().fold(None, |rules, dir| {
            let file = dir.join(".gitignore");
            let regular = file.symlink_metadata().is_ok_and(|meta| meta.is_file());
            if regular {
                Some(Rules::read(&file, rules))
            } else {
                rules
            }
        });
        Self {
            at: cwd.to_path_buf(),
            path: String::new(),
            rules,
        }
    }

    fn is_dir(&self) -> bool {
        self.path.ends_with('/')
    }

    fn name(&self) -> &str {
        let path = self.path.trim_end_matches('/');
        path.rsplit('/').next().unwrap_or(path)
    }

    /// What this directory holds, by name, without what is hidden, skipped or
    /// ignored.
    fn children(&self) -> Vec<Self> {
        let Ok(entries) = std::fs::read_dir(&self.at) else {
            return Vec::new();
        };
        let mut rules = self.rules.clone();
        let mut found = Vec::new();
        for entry in entries.flatten() {
            // `file_type` does not follow a symlink, so one is neither a file
            // nor a directory here and is left out.
            let (Ok(kind), Ok(name)) = (entry.file_type(), entry.file_name().into_string()) else {
                continue;
            };
            if name == ".gitignore" && kind.is_file() {
                rules = Some(Rules::read(&entry.path(), rules));
            }
            let skipped = kind.is_dir() && SKIPPED_DIRS.contains(&name.as_str());
            if (kind.is_file() || kind.is_dir())
                && !name.starts_with('.')
                && !skipped
                && can_be_written(&name)
            {
                found.push((name, kind.is_dir()));
            }
        }
        found.sort_unstable();
        found
            .into_iter()
            .map(|(name, is_dir)| (self.at.join(&name), name, is_dir))
            .filter(|(at, _, is_dir)| !rules.as_ref().is_some_and(|r| r.ignore(at, *is_dir)))
            .map(|(at, name, is_dir)| Self {
                at,
                path: format!("{}{name}{}", self.path, if is_dir { "/" } else { "" }),
                rules: rules.clone(),
            })
            .collect()
    }
}

/// Whether a mention can hold `name`: it has no quote and no control
/// character.
fn can_be_written(name: &str) -> bool {
    // A quote would end the mention early, and a line break or an escape has
    // no place in the draft.
    !name.contains(|c: char| c == '"' || c.is_control())
}

/// The `.gitignore` files that apply in a directory, the nearest first.
struct Rules {
    own: Gitignore,
    above: Option<Arc<Rules>>,
}

impl Rules {
    fn read(file: &Path, above: Option<Arc<Self>>) -> Arc<Self> {
        // A line that does not parse is dropped, as git does.
        let (own, _) = Gitignore::new(file);
        Arc::new(Self { own, above })
    }

    /// Whether the nearest file with a say about `path` ignores it.
    fn ignore(&self, path: &Path, is_dir: bool) -> bool {
        let said = self.own.matched(path, is_dir);
        match &self.above {
            Some(above) if said.is_none() => above.ignore(path, is_dir),
            _ => said.is_ignore(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOUNDS: Bounds = Bounds {
        entries: 1000,
        depth: 32,
    };

    /// A workspace with `files` in it; a name ending in `/` is a directory.
    fn tree(files: &[&str]) -> tempfile::TempDir {
        let ws = tempfile::tempdir().unwrap();
        for file in files {
            write(ws.path(), file, "");
        }
        ws
    }

    fn write(root: &Path, file: &str, text: &str) {
        let at = root.join(file);
        if file.ends_with('/') {
            std::fs::create_dir_all(at).unwrap();
        } else {
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, text).unwrap();
        }
    }

    fn walk(root: &Path, prefix: &str, bounds: &Bounds) -> Index {
        Index::walk(root, prefix, bounds, || false)
    }

    fn paths(root: &Path) -> Vec<String> {
        let index = walk(root, "", &BOUNDS);
        assert!(!index.partial);
        index.paths
    }

    #[test]
    fn a_walk_lists_files_and_directories_level_by_level() {
        let ws = tree(&["src/tui/app.rs", "src/main.rs", "README.md", "empty/"]);
        assert_eq!(
            paths(ws.path()),
            [
                "README.md",
                "empty/",
                "src/",
                "src/main.rs",
                "src/tui/",
                "src/tui/app.rs"
            ]
        );
    }

    #[test]
    fn hidden_entries_and_build_output_are_skipped() {
        let ws = tree(&[
            ".env",
            ".git/config",
            "web/node_modules/x/index.js",
            "target/debug/sakana",
            "py/__pycache__/a.pyc",
            "py/target",
            "py/a.py",
        ]);
        // Only a directory of that name is build output.
        assert_eq!(paths(ws.path()), ["py/", "web/", "py/a.py", "py/target"]);
    }

    #[test]
    fn gitignore_files_apply_nested_and_negated() {
        let ws = tree(&[
            "a.log",
            "keep.log",
            "dist/out.js",
            "sub/b.log",
            "sub/c.txt",
            "sub/dist/d.js",
            "sub/deep/e.log",
        ]);
        write(ws.path(), ".gitignore", "*.log\n!keep.log\n/dist/\n");
        write(ws.path(), "sub/.gitignore", "!b.log\nc.txt\n");
        assert_eq!(
            paths(ws.path()),
            [
                "keep.log",
                "sub/",
                "sub/b.log",
                "sub/deep/",
                "sub/dist/",
                "sub/dist/d.js"
            ]
        );
    }

    /// The repository's rules reach a workspace opened below its top. Outside
    /// a repository, a `.gitignore` above the workspace is somebody else's.
    #[test]
    fn rules_above_the_workspace_apply_within_a_repository() {
        let top = tree(&["ws/a.log", "ws/a.rs"]);
        write(top.path(), ".gitignore", "*.log\n");
        let ws = top.path().join("ws");
        assert_eq!(paths(&ws), ["a.log", "a.rs"]);
        std::fs::create_dir(top.path().join(".git")).unwrap();
        assert_eq!(paths(&ws), ["a.rs"]);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_special_files_are_not_listed() {
        use std::os::unix::fs::symlink;
        let ws = tree(&["real/a.rs"]);
        symlink(ws.path().join("real"), ws.path().join("linked")).unwrap();
        symlink(ws.path().join("real/a.rs"), ws.path().join("a.rs")).unwrap();
        symlink(ws.path(), ws.path().join("real/loop")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(ws.path().join("pipe"))
            .status();
        assert!(made.unwrap().success());
        assert_eq!(paths(ws.path()), ["real/", "real/a.rs"]);
        // Nor does a typed prefix go through one.
        assert_eq!(walk(ws.path(), "linked/", &BOUNDS), Index::default());
    }

    #[cfg(unix)]
    #[test]
    fn a_name_the_mention_cannot_hold_is_not_listed() {
        let ws = tree(&["a b.rs", "a\"b.rs", "a\nb.rs", "a\u{1b}b.rs"]);
        assert_eq!(paths(ws.path()), ["a b.rs"]);
    }

    #[test]
    fn a_cut_walk_keeps_the_shallow_paths_and_says_so() {
        let ws = tree(&["a/b/c.rs", "a/d.rs", "e.rs"]);
        let cut = |entries| {
            let index = walk(ws.path(), "", &Bounds { entries, ..BOUNDS });
            (index.paths.join(" "), index.partial)
        };
        assert_eq!(cut(3), ("a/ e.rs a/b/".into(), true));
        assert_eq!(cut(5), ("a/ e.rs a/b/ a/d.rs a/b/c.rs".into(), false));

        let shallow = walk(ws.path(), "", &Bounds { depth: 2, ..BOUNDS });
        assert_eq!(shallow.paths, ["a/", "e.rs", "a/b/", "a/d.rs"]);
        assert!(shallow.partial);
        let whole = walk(ws.path(), "", &Bounds { depth: 3, ..BOUNDS });
        assert!(!whole.partial);
    }

    #[test]
    fn a_prefix_walks_only_its_directory() {
        let ws = tree(&[
            "Core/src/policy.rs",
            "Core/Cargo.toml",
            "cli/src/a.rs",
            "z/",
        ]);
        write(ws.path(), "Core/.gitignore", "Cargo.toml\n");
        let under = |prefix| {
            walk(
                ws.path(),
                prefix,
                &Bounds {
                    entries: 2,
                    ..BOUNDS
                },
            )
        };
        assert_eq!(under("core/").paths, ["Core/src/", "Core/src/policy.rs"]);
        assert_eq!(under("Core/src/").paths, ["Core/src/policy.rs"]);
        for nothing in ["z/", "nope/", "Core/nope/", "Core/Cargo.toml/", "core//"] {
            assert_eq!(under(nothing), Index::default(), "{nothing}");
        }
    }

    #[test]
    fn a_cancelled_walk_stops() {
        let ws = tree(&["a/b.rs"]);
        let index = Index::walk(ws.path(), "", &BOUNDS, || true);
        assert_eq!(index.paths, [""; 0]);
    }

    fn rank(paths: &[&str], query: &str, recent: &[&str]) -> Vec<String> {
        let index = Index {
            paths: paths.iter().map(|p| p.to_string()).collect(),
            partial: false,
        };
        index.rank(query, recent)
    }

    #[test]
    fn matches_go_from_the_exact_name_to_the_subsequence() {
        let paths = [
            "k/e/y/s/u/b/x.rs",
            "src/monkeys/a.rs",
            "src/tui/keys.rs",
            "long/way/down/keys",
            "none.rs",
        ];
        assert_eq!(
            rank(&paths, "KEYS", &[]),
            [
                "long/way/down/keys",
                "src/tui/keys.rs",
                "src/monkeys/a.rs",
                "k/e/y/s/u/b/x.rs"
            ]
        );
        assert_eq!(rank(&["Src/Main.rs"], "main.RS", &[]), ["Src/Main.rs"]);
        assert_eq!(rank(&paths, "zzz", &[]), [""; 0]);
    }

    #[test]
    fn the_shorter_path_wins_a_tie() {
        assert_eq!(
            rank(&["a/long/mod.rs", "b/mod.rs", "mod.rs"], "mod", &[]),
            ["mod.rs", "b/mod.rs", "a/long/mod.rs"]
        );
        assert_eq!(
            rank(&["m-o-d-long.txt", "m-o-d.txt"], "mod", &[]),
            ["m-o-d.txt", "m-o-d-long.txt"]
        );
    }

    /// A directory's name counts as a name, and once it is typed whole its
    /// contents lead.
    #[test]
    fn a_typed_directory_gives_way_to_its_contents() {
        let paths = ["core/", "core/src/", "x/core/", "core/src/policy.rs"];
        assert_eq!(rank(&paths, "core", &[])[..2], ["core/", "x/core/"]);
        assert_eq!(
            rank(&paths, "core/", &[]),
            ["core/src/", "core/src/policy.rs", "x/core/"]
        );
    }

    /// Writing it again would change nothing, recent or not.
    #[test]
    fn a_path_the_query_spells_is_left_out() {
        let paths = ["a.rs", "b/a.rs"];
        assert_eq!(rank(&paths, "b/a.rs", &["b/a.rs"]), [""; 0]);
        assert_eq!(rank(&paths, "a.rs", &["a.rs"]), ["b/a.rs"]);
        assert_eq!(rank(&paths, "A.rs", &[]), ["a.rs", "b/a.rs"]);
    }

    #[test]
    fn recent_paths_lead_among_those_that_match_alike() {
        let paths = ["a.rs", "b/a.rs", "c/deep/a.rs", "d.md"];
        let recent = ["d.md", "c/deep/a.rs", "b/a.rs"];
        assert_eq!(
            rank(&paths, "a.r", &recent),
            ["c/deep/a.rs", "b/a.rs", "a.rs"]
        );
        assert_eq!(
            rank(&paths, "", &["c/deep/a.rs"]),
            ["c/deep/a.rs", "a.rs", "d.md", "b/a.rs"]
        );
    }

    /// A file named as typed is the one meant, whatever was completed last.
    #[test]
    fn a_better_match_beats_a_recent_path() {
        let paths = ["src/app.rs", "src/app/keys.rs", "src/"];
        let recent = ["src/app/keys.rs"];
        assert_eq!(
            rank(&paths, "app.rs", &recent),
            ["src/app.rs", "src/app/keys.rs"]
        );
        assert_eq!(rank(&paths, "sr", &recent)[0], "src/");
    }

    /// A partial index may have missed a path that was completed before.
    #[test]
    fn a_recent_path_the_index_lacks_is_still_ranked() {
        assert_eq!(rank(&["a.rs"], "a", &["deep/a.rs"]), ["deep/a.rs", "a.rs"]);
    }

    #[test]
    fn a_bare_query_lists_the_shallowest_first() {
        assert_eq!(
            rank(&["a/b/c.rs", "a/b/", "a/", "long-name.rs"], "", &[]),
            ["a/", "long-name.rs", "a/b/", "a/b/c.rs"]
        );
    }
}
