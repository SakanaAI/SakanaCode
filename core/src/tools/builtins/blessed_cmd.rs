//! `@std/blessed_cmd` — run predefined blessed command with escalated permissions.
//!
//! Value arguments may specify `"checks": ["is_file", "readable"]` (all must
//! pass). `is_file` and `is_dir` follow symlinks; `not_exist` rejects existing
//! entries, including dangling symlinks. `readable` and `writable` check the
//! invocation's policy, not OS permissions. Checks run relative to its cwd.
//! Checked paths cannot start with `-`; use `./` for such filenames so a
//! downstream command cannot reinterpret a path as an option.
//! They are preflight checks, not a filesystem sandbox for the child process.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Context};
use path_clean::PathClean;
use serde::Deserialize;

use super::BuiltinModule;
use crate::client::protocol::ToolSpec;
use crate::constants::tool::CAPTURE_MAX_BYTES;
use crate::ioutils::read_capped;
use crate::pathutils::{resolve_relative, resolve_symlinks};
use crate::policy::{Policy, ReadMode, WriteMode};
use crate::process_tree::ProcessTree;
use crate::tools::macros::define_tool;
use crate::tools::registry::ModuleSpec;
use crate::tools::tooldefs::{ToolArgs, ToolImpl, ToolOutput};
use crate::tools::ToolCapability;

pub(super) struct BlessedCmdModule;

/// A filesystem property or policy permission required of a path argument.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PathCheck {
    IsFile,
    IsDir,
    NotExist,
    Readable,
    Writable,
}

/// A path argument and the checks to apply in the invocation's context.
#[derive(Clone, Debug)]
struct PathBufWithChecks {
    path: PathBuf,
    checks: Vec<PathCheck>,
}

impl PathBufWithChecks {
    fn parser(checks: Vec<PathCheck>) -> clap::builder::ValueParser {
        clap::builder::ValueParser::new(move |value: &str| {
            if value.is_empty() {
                return Err("path must not be empty");
            }
            if value.starts_with('-') {
                return Err("path must not start with '-'; prefix a relative filename with './'");
            }
            Ok(Self {
                path: PathBuf::from(value),
                checks: checks.clone(),
            })
        })
    }

    fn validate(&self, cwd: &Path, policy: &Policy) -> anyhow::Result<()> {
        let path = resolve_relative(cwd, &self.path);
        anyhow::ensure!(
            path.is_absolute(),
            "path requires an absolute working directory"
        );
        // Resolve before normalizing `..`: a link can change which parent it names.
        let resolved = resolve_symlinks(&path)
            .ok_or_else(|| anyhow!("cannot resolve path {}", path.display()))?;
        let lexical = path.clean();
        for check in &self.checks {
            let allowed = match check {
                PathCheck::IsFile => std::fs::metadata(&path)?.is_file(),
                PathCheck::IsDir => std::fs::metadata(&path)?.is_dir(),
                // A dangling symlink is an existing entry, not a free destination.
                PathCheck::NotExist => match std::fs::symlink_metadata(&path) {
                    Ok(_) => false,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
                    Err(error) => return Err(error.into()),
                },
                PathCheck::Readable => policy.check_read(&lexical) && policy.check_read(&resolved),
                PathCheck::Writable => {
                    policy.check_write(&lexical) && policy.check_write(&resolved)
                }
            };
            anyhow::ensure!(allowed, "path {} failed {check:?}", path.display());
        }
        Ok(())
    }
}

/// Validate typed path values at every level of a parsed invocation.
fn validate_paths(matches: &clap::ArgMatches, cwd: &Path, policy: &Policy) -> anyhow::Result<()> {
    for id in matches.ids() {
        if let Ok(Some(paths)) = matches.try_get_many::<PathBufWithChecks>(id.as_str()) {
            for path in paths {
                path.validate(cwd, policy)?;
            }
        }
    }
    if let Some((_, nested)) = matches.subcommand() {
        validate_paths(nested, cwd, policy)?;
    }
    Ok(())
}

/// A blessed command together with the rules it may run under.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowListEntry {
    /// Command name this entry addresses.
    cmd: String,

    /// Aliases for matching other commands with the same argument patterns.
    ///
    /// This is almost only for "docker" and "podman"
    #[serde(default)]
    aliases: BTreeSet<String>,

    /// Allowed argument patterns, each paired with what it needs.
    #[serde(default)]
    rules: Vec<Rule>,
}

impl AllowListEntry {
    /// Render every invocation this entry accepts, one per line.
    ///
    /// `cmd` is the word each line starts with, so that an alias renders
    /// under the name the caller asked for.
    fn render_usage(&self, cmd: &str) -> Vec<String> {
        let mut lines = Vec::new();
        for rule in &self.rules {
            for pattern in &rule.patterns {
                pattern.usage(&[cmd.to_owned()], &mut lines);
            }
        }
        lines
    }
}

/// One capability requirement and the argument patterns that fit inside it.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    capability: Capability,
    patterns: Vec<ArgDef>,
}

/// The read, write and network access a pattern needs to run.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Capability {
    read: ReadMode,
    write: WriteMode,
    network: bool,
}

/// A node of an argument pattern: a subcommand or a single parameter.
#[allow(
    clippy::large_enum_variant,
    reason = "clap::Arg is a builder type and patterns are parsed once at startup"
)]
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum ArgDef {
    Subcommand(Subcommand),
    Parameter(#[serde(deserialize_with = "deserialize_arg")] clap::Arg),
}

/// A subcommand of a blessed command and the arguments it accepts.
///
/// `cmd` may be omitted to describe the arguments of the command itself,
/// which is how a pattern that starts with a flag (`ssh -G <host>`) is
/// written.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Subcommand {
    #[serde(default)]
    cmd: Option<String>,
    #[serde(default)]
    allowed_args: Vec<ArgDef>,
}

impl ArgDef {
    /// Return true if `argv` is exactly what this pattern node allows.
    ///
    /// `argv` excludes the command name and, for a subcommand node, starts
    /// with the subcommand word.
    fn validate(&self, argv: &[String], cwd: &Path, policy: &Policy) -> bool {
        self.parser()
            .try_get_matches_from(argv)
            .is_ok_and(|matches| validate_paths(&matches, cwd, policy).is_ok())
    }

    /// Build the clap parser that recognises this pattern node.
    ///
    /// The parser reads `argv` as-is (see [`clap::Command::no_binary_name`])
    /// because the command name is already validated separately.
    fn parser(&self) -> clap::Command {
        let root = root_command();
        match self {
            // A node without a leading word takes the root's own arguments.
            Self::Subcommand(sub) if sub.cmd.is_none() => sub.append_to(root),
            Self::Subcommand(sub) => root.subcommand_required(true).subcommand(sub.command()),
            Self::Parameter(param) => root.arg(param.clone()),
        }
    }

    /// Append the invocations this node accepts to `lines`, rooted at `prefix`.
    fn usage(&self, prefix: &[String], lines: &mut Vec<String>) {
        match self {
            Self::Subcommand(sub) => sub.usage(prefix, lines),
            // A bare parameter pattern describes an argument of the command
            // itself, so it starts no new word.
            Self::Parameter(param) => push_usage(lines, prefix, &[param]),
        }
    }
}

/// Build the parser a pattern is recognised with.
///
/// `no_binary_name` makes clap read `argv` as the arguments alone; the deny
/// flags keep the implicit `--help` from widening what a pattern accepts.
fn root_command() -> clap::Command {
    clap::Command::new("blessed_cmd")
        .no_binary_name(true)
        .disable_help_flag(true)
        .disable_help_subcommand(true)
}

impl Subcommand {
    /// Build the clap parser for this subcommand and its arguments.
    fn command(&self) -> clap::Command {
        let cmd = self
            .cmd
            .as_ref()
            .map_or_else(|| clap::Command::new("blessed_cmd"), clap::Command::new);
        self.append_to(cmd.disable_help_flag(true).disable_help_subcommand(true))
    }

    /// Add this node's arguments and subcommands to `cmd`.
    fn append_to(&self, cmd: clap::Command) -> clap::Command {
        self.allowed_args.iter().fold(cmd, |cmd, arg| match arg {
            ArgDef::Subcommand(nested) => cmd.subcommand(nested.command()),
            ArgDef::Parameter(param) => cmd.arg(param.clone()),
        })
    }

    /// Append the invocations this node accepts to `lines`, rooted at `prefix`.
    fn usage(&self, prefix: &[String], lines: &mut Vec<String>) {
        let mut prefix = prefix.to_vec();
        prefix.extend(self.cmd.iter().cloned());

        let mut own = Vec::new();
        let mut nested = Vec::new();
        for arg in &self.allowed_args {
            match arg {
                ArgDef::Parameter(param) => own.push(param),
                ArgDef::Subcommand(sub) => nested.push(sub),
            }
        }

        // A node that only delegates to subcommands is not an invocation of
        // its own.
        if nested.is_empty() || !own.is_empty() {
            push_usage(lines, &prefix, &own);
        }
        for sub in nested {
            sub.usage(&prefix, lines);
        }
    }
}

/// Push `prefix` and `args` as one line, unless it is listed already.
fn push_usage(lines: &mut Vec<String>, prefix: &[String], args: &[&clap::Arg]) {
    let mut line = prefix.join(" ");
    for arg in args {
        line.push(' ');
        line.push_str(&render_arg(arg));
    }
    if !lines.contains(&line) {
        lines.push(line);
    }
}

/// Render one argument, e.g. `--state (-s) ARG` or `[--comments (-c)]`.
fn render_arg(arg: &clap::Arg) -> String {
    let text = match (arg.get_long(), arg.get_short()) {
        (Some(long), Some(short)) => format!("--{long} (-{short})"),
        (Some(long), None) => format!("--{long}"),
        (None, Some(short)) => format!("-{short}"),
        // No long or short: a positional that takes its value in place.
        (None, None) => return optional(arg, format!("<{}>", arg.get_id().as_str())),
    };
    let text = if matches!(arg.get_action(), clap::ArgAction::SetTrue) {
        text
    } else {
        format!("{text} ARG")
    };
    optional(arg, text)
}

/// Wrap `text` in brackets when the caller may leave the argument out.
fn optional(arg: &clap::Arg, text: String) -> String {
    if arg.is_required_set() {
        text
    } else {
        format!("[{text}]")
    }
}

/// serde custom deserializer for clap::Arg.
fn deserialize_arg<'de, D>(d: D) -> Result<clap::Arg, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Spec {
        id: String,
        long: Option<String>,
        short: Option<char>,
        #[serde(default)]
        required: bool,
        #[serde(default)]
        flag: bool,
        /// Filesystem checks and policy permissions, combined with AND.
        #[serde(default)]
        checks: Vec<PathCheck>,
    }

    let spec = Spec::deserialize(d)?;

    if spec.flag && !spec.checks.is_empty() {
        return Err(serde::de::Error::custom(
            "path checks require an argument value",
        ));
    }

    let mut arg = clap::Arg::new(spec.id).required(spec.required);

    if let Some(long) = spec.long {
        arg = arg.long(long);
    }

    if let Some(short) = spec.short {
        arg = arg.short(short);
    }

    if spec.flag {
        arg = arg.action(clap::ArgAction::SetTrue);
    }
    if !spec.checks.is_empty() {
        arg = arg.value_parser(PathBufWithChecks::parser(spec.checks));
    }

    Ok(arg)
}

const ALLOW_LIST_JSON: &str = include_str!("./blessed_cmd_list.json");

static ALLOW_LIST: LazyLock<Vec<AllowListEntry>> =
    LazyLock::new(|| serde_json::from_str(ALLOW_LIST_JSON).expect("builtin JSON must be parsable"));

impl BuiltinModule for BlessedCmdModule {
    fn spec(&self) -> ModuleSpec {
        ModuleSpec::new(
            "@std/blessed_cmd",
            "Shell",
            "Run predefined blessed commands directly outside of the session sandbox.",
            true,
        )
    }

    fn tools(&self) -> Vec<(ToolSpec, Arc<ToolImpl>, Vec<ToolCapability>)> {
        vec![
            (
                blessed_cmd_spec(),
                ToolImpl::from_async_fn(blessed_cmd),
                vec![ToolCapability::ProcessExec],
            ),
            // Answers from the builtin list alone — no gated capability.
            (
                blessed_cmd_help_spec(),
                ToolImpl::from_async_fn(blessed_cmd_help),
                Vec::new(),
            ),
        ]
    }
}

/// List the commands the allow list blesses, aliases included.
fn supported_commands() -> String {
    ALLOW_LIST
        .iter()
        .flat_map(|entry| {
            std::iter::once(entry.cmd.as_str()).chain(entry.aliases.iter().map(String::as_str))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Render the invocations `cmd` accepts, or explain that it is not blessed.
fn usage_lines(cmd: &str) -> anyhow::Result<Vec<String>> {
    ALLOW_LIST
        .iter()
        .find(|entry| entry.cmd == cmd || entry.aliases.contains(cmd))
        .map(|entry| entry.render_usage(cmd))
        .ok_or_else(|| {
            anyhow!(
                "cmd={cmd} is not blessed; supported commands: {}.",
                supported_commands()
            )
        })
}

/// Render the help text for `cmd`, legend included.
fn help_text(cmd: &str) -> anyhow::Result<String> {
    let lines = usage_lines(cmd)?;
    Ok(format!(
        "Allowed arguments:\n\
         Notation: [...] optional, (...) short flag, ARG takes a value, <name> positional.\n\
         {}",
        lines.join("\n")
    ))
}

fn blessed_cmd_spec() -> ToolSpec {
    let commands = supported_commands();
    serde_json::from_value(serde_json::json!({
        "type": "function",
        "name": "blessed_cmd",
        "description": format!(
            "Run a predefined blessed command and return its combined stdout/stderr and exit code. Use this when the `bash` tool fails with a permission error. For security, the arguments go in an `args` array rather than in a command string. Supported commands: {commands}."
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "cmd": {
                    "type": "string",
                    "description": "Name of the command to run. Must be one of the supported commands."
                },
                "args": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Arguments to pass to the command. The command name itself, i.e. `argv[0]`, is not included."
                },
                "timeout": {
                    "type": "integer",
                    "description": "Time limit in milliseconds (default 600000 = 10 minutes, max 1800000 = 30 minutes). When it expires, the command is killed and reported as timed out."
                }
            },
            "required": ["cmd", "args"]
        }
    })).expect("builtin JSON must be parsable")
}

/// Check that `args` may run under `cmd` and that the policy grants what the
/// matched pattern needs.
fn validate_args(cmd: &str, args: &[String], policy: &Policy, cwd: &Path) -> anyhow::Result<()> {
    for entry in ALLOW_LIST.iter() {
        if cmd != entry.cmd && !entry.aliases.contains(cmd) {
            continue;
        }

        for rule in &entry.rules {
            if !policy.check(
                &rule.capability.read,
                &rule.capability.write,
                rule.capability.network,
            ) {
                continue;
            }

            if rule
                .patterns
                .iter()
                .any(|pattern| pattern.validate(args, cwd, policy))
            {
                return Ok(());
            }
        }
        return Err(anyhow!(
            "cmd={cmd} {args:?} did not match blessed argument patterns."
        ));
    }
    Err(anyhow!("cmd={cmd} is not blessed."))
}

async fn blessed_cmd(tool_args: ToolArgs) -> anyhow::Result<ToolOutput> {
    #[derive(Deserialize)]
    struct Args {
        cmd: String,
        args: Vec<String>,
        timeout: Option<u64>,
    }
    let args: Args = serde_json::from_value(tool_args.args)?;

    validate_args(&args.cmd, &args.args, &tool_args.policy, &tool_args.cwd)?;

    let workdir = tool_args.cwd.clone();

    let started = std::time::Instant::now();
    let mut cmd = tokio::process::Command::new(&args.cmd);
    // The command runs outside the sandbox, so its environment must not carry
    // the API keys the session was started with.
    for key in crate::providers::api_key_envs() {
        cmd.env_remove(key);
    }
    let mut child = cmd
        .args(&args.args)
        .current_dir(workdir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("blessed execution")?;

    let tree = ProcessTree::of(&child);
    let timeout = std::time::Duration::from_millis(args.timeout.unwrap_or(600_000).min(1_800_000));
    let run = async {
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (stdout, stderr) = tokio::join!(
            read_capped(stdout, CAPTURE_MAX_BYTES),
            read_capped(stderr, CAPTURE_MAX_BYTES),
        );
        anyhow::Ok((
            stdout.context("read stdout")?,
            stderr.context("read stderr")?,
            child.wait().await.context("bash")?,
        ))
    };
    let (stdout, stderr, status) = tokio::select! {
        _ = tool_args.cancel.cancelled() => anyhow::bail!("cancelled"),
        res = tokio::time::timeout(timeout, run) => match res {
            Ok(r) => r?,
            // kill_on_drop reaps the child as the run future drops.
            Err(_) => anyhow::bail!("command timed out after {}s", timeout.as_secs()),
        },
    };
    tree.release();

    let code = status.code().unwrap_or(-1);
    Ok(ToolOutput {
        // Line 1 must stay `exit code N`: cli's transcript replay parses it.
        // Line 2 is `elapsed N.Ns`, timed from spawn so sandbox setup counts.
        output: format!(
            "exit code {code}\nelapsed {:.1}s\n{}{}",
            started.elapsed().as_secs_f64(),
            stdout.render("stdout"),
            stderr.render("stderr"),
        ),
        exit_code: Some(code),
        used: Vec::new(),
        images: Vec::new(),
    })
}

define_tool!(
    name = "blessed_cmd_help",
    description = "List the invocations `blessed_cmd` accepts for a command. Use this before `blessed_cmd` when unsure which subcommands or flags are allowed.",
    args = {
        cmd: String => ( type = "string", description = "Name of the command to describe, e.g. `gh`." ),
    },
    required = ["cmd"],
    spec_fn = blessed_cmd_help_spec,
    async fn blessed_cmd_help(args, _cwd, _policy, _cancel) {
        Ok(ToolOutput::text(help_text(&args.cmd)?))
    }
);

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn parse_patterns(json: &str) -> Vec<ArgDef> {
        serde_json::from_str(json).unwrap()
    }

    fn matches(patterns: &[ArgDef], args: &[&str]) -> bool {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        patterns
            .iter()
            .any(|pattern| pattern.validate(&args, Path::new("/workspace"), &Policy::full_access()))
    }

    fn validate_args(cmd: &str, args: &[String], policy: &Policy) -> anyhow::Result<()> {
        super::validate_args(cmd, args, policy, Path::new("/workspace"))
    }

    #[test]
    fn path_checks_cover_files_directories_missing_paths_and_policy() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("file"), "content").unwrap();
        std::fs::create_dir(root.join("dir")).unwrap();
        let writable = Policy::workspace_write([root.clone()]);
        let read_only = Policy::read_only([root.clone()]);
        let check = |path: &str, checks, policy: &Policy| {
            PathBufWithChecks {
                path: path.into(),
                checks,
            }
            .validate(&root, policy)
            .is_ok()
        };

        assert!(check(
            "file",
            vec![PathCheck::IsFile, PathCheck::Readable],
            &read_only
        ));
        assert!(check("dir", vec![PathCheck::IsDir], &read_only));
        assert!(!check("file", vec![PathCheck::IsDir], &read_only));
        assert!(!check("dir", vec![PathCheck::IsFile], &read_only));
        assert!(!check("missing", vec![PathCheck::IsFile], &read_only));
        assert!(!check("missing", vec![PathCheck::IsDir], &read_only));
        assert!(!check("file", vec![PathCheck::NotExist], &writable));
        assert!(!check("dir", vec![PathCheck::NotExist], &writable));
        assert!(check(
            "new/child",
            vec![PathCheck::NotExist, PathCheck::Writable],
            &writable
        ));
        assert!(check("file", vec![PathCheck::Writable], &writable));
        assert!(!check("file", vec![PathCheck::Writable], &read_only));
        assert!(!check("file", vec![PathCheck::Readable], &Policy::strict()));
        assert!(!check("../outside", vec![PathCheck::Writable], &writable));
        assert!(!check("../outside", vec![PathCheck::Readable], &read_only));
        assert!(!check(".git/config", vec![PathCheck::Writable], &writable));
        assert!(!check("file/child", vec![PathCheck::NotExist], &writable));
        let absolute = PathBufWithChecks {
            path: root.join("file"),
            checks: vec![PathCheck::IsFile, PathCheck::Readable],
        };
        assert!(absolute.validate(&root.join("dir"), &read_only).is_ok());
    }

    #[test]
    fn json_path_checks_survive_nested_clap_parsing_and_use_invocation_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("file"), "content").unwrap();
        let policy = Policy::read_only([root.clone()]);
        let patterns = parse_patterns(
            r#"[{"cmd":"outer","allowed_args":[
            {"cmd":"inner","allowed_args":[
                {"id":"path","required":true,"checks":["is_file","readable"]},
                {"id":"verbose","long":"verbose","flag":true},
                {"id":"output","long":"output","checks":["not_exist","writable"]}
            ]}
        ]}]"#,
        );
        let accepts = |words: &[&str], policy: &Policy| {
            let args = words
                .iter()
                .map(|word| (*word).to_owned())
                .collect::<Vec<_>>();
            patterns[0].validate(&args, &root, policy)
        };
        assert!(accepts(&["outer", "inner", "file", "--verbose"], &policy));
        assert!(!accepts(&["outer", "inner", "missing"], &policy));
        assert!(!accepts(&["outer", "inner", ""], &policy));
        assert!(!accepts(
            &["outer", "inner", "file", "--output", "new"],
            &policy
        ));
        assert!(accepts(
            &["outer", "inner", "file", "--output", "new"],
            &Policy::workspace_write([root.clone()])
        ));
    }

    #[test]
    fn path_check_definitions_reject_unknown_checks_and_boolean_flags() {
        for json in [
            r#"[{"id":"path","checks":["unknown"]}]"#,
            r#"[{"id":"path","long":"path","flag":true,"checks":["readable"]}]"#,
        ] {
            assert!(serde_json::from_str::<Vec<ArgDef>>(json).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn path_checks_resolve_links_before_parents_and_reject_dangling_entries() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("workspace");
        let outside = base.join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        symlink(&outside, root.join("escape")).unwrap();
        symlink(root.join("missing"), root.join("dangling")).unwrap();
        symlink("loop", root.join("loop")).unwrap();
        std::fs::write(root.join("file"), "content").unwrap();
        symlink("file", root.join("alias")).unwrap();
        let policy = Policy::workspace_write([root.clone()]);
        let check = |path: &str, checks| {
            PathBufWithChecks {
                path: path.into(),
                checks,
            }
            .validate(&root, &policy)
            .is_ok()
        };
        assert!(check("alias", vec![PathCheck::IsFile, PathCheck::Readable]));
        assert!(!check("escape/new", vec![PathCheck::Writable]));
        assert!(!check("escape/../new", vec![PathCheck::Writable]));
        assert!(!check("escape/new", vec![PathCheck::Readable]));
        assert!(!check("dangling", vec![PathCheck::NotExist]));
        assert!(!check("loop", vec![PathCheck::NotExist]));
    }

    #[test]
    fn patterns_reject_arguments_they_do_not_list() {
        let patterns = parse_patterns(
            r#"[
              {"cmd": "view", "allowed_args": [
                {"id": "target", "required": true},
                {"id": "comments", "long": "comments", "flag": true},
                {"id": "state", "long": "state"}
              ]},
              {"cmd": "list", "allowed_args": [{"id": "limit", "short": "L"}]}
            ]"#,
        );

        assert!(matches(&patterns, &["view", "42"]));
        assert!(matches(&patterns, &["view", "42", "--comments"]));
        assert!(matches(
            &patterns,
            &["view", "--comments", "--state", "open", "42"]
        ));
        assert!(matches(&patterns, &["view", "42", "--state=open"]));
        assert!(matches(&patterns, &["list"]));
        assert!(matches(&patterns, &["list", "-L", "5"]));

        assert!(!matches(&patterns, &[]));
        assert!(!matches(&patterns, &["view"]));
        assert!(!matches(&patterns, &["view", "42", "43"]));
        assert!(!matches(&patterns, &["view", "42", "--json"]));
        assert!(!matches(&patterns, &["view", "42", "--state"]));
        assert!(!matches(&patterns, &["list", "42"]));
        assert!(!matches(&patterns, &["bogus"]));
    }

    #[test]
    fn empty_arguments_match_a_pattern_without_required_parts() {
        let patterns = parse_patterns(
            r#"[{"cmd": "status", "allowed_args": [
                 {"id": "short", "long": "short", "flag": true}
               ]}]"#,
        );

        assert!(matches(&patterns, &["status"]));
        assert!(matches(&patterns, &["status", "--short"]));
        assert!(!matches(&patterns, &["status", "-s"]));
        assert!(!matches(&patterns, &[]));
    }

    #[test]
    fn blessed_commands_need_matching_capabilities() {
        let args = |words: &[&str]| -> Vec<String> {
            words.iter().map(|word| (*word).to_owned()).collect()
        };
        let roots = [PathBuf::from("/workspace")];
        let networked = Policy::read_only(roots.clone()).allow_network(true);

        assert!(validate_args("gh", &args(&["pr", "view", "42"]), &networked).is_ok());
        assert!(validate_args("gh", &args(&["pr", "diff", "--name-only"]), &networked).is_ok());
        assert!(validate_args(
            "gh",
            &args(&["issue", "view", "12", "--comments"]),
            &networked
        )
        .is_ok());
        assert!(validate_args("gh", &args(&["pr", "view", "--json"]), &networked).is_err());
        assert!(validate_args("gh", &args(&["api", "repos"]), &networked).is_err());
        assert!(validate_args("cargo", &args(&["build"]), &networked).is_err());

        // `gh` reaches the network, so a policy that denies it must not run the
        // command, and a policy that reads less than the pattern needs neither.
        assert!(validate_args(
            "gh",
            &args(&["pr", "view", "42"]),
            &Policy::read_only(roots)
        )
        .is_err());
        assert!(validate_args("gh", &args(&["pr", "view", "42"]), &Policy::strict()).is_err());
    }

    #[test]
    fn docker_commands_stay_on_the_local_engine() {
        let args = |words: &[&str]| -> Vec<String> {
            words.iter().map(|word| (*word).to_owned()).collect()
        };
        let roots = [PathBuf::from("/workspace")];
        let offline_read_only = Policy::read_only(roots.clone());
        let online_read_only = Policy::read_only(roots.clone()).allow_network(true);
        let offline_writable = Policy::workspace_write(roots.clone());
        let online_writable = Policy::workspace_write(roots).allow_network(true);

        // Local engine reads need no network at all.
        for accepted in [
            ["ps", "-a"].as_slice(),
            ["logs", "api", "--tail", "50"].as_slice(),
            ["images", "-q"].as_slice(),
            ["image", "ls", "alpine"].as_slice(),
            ["stats", "--no-stream"].as_slice(),
            ["system", "df", "-v"].as_slice(),
            ["volume", "ls"].as_slice(),
            ["network", "ls"].as_slice(),
            ["compose", "ps", "web"].as_slice(),
            ["compose", "logs", "web", "--tail", "20"].as_slice(),
        ] {
            assert!(
                validate_args("docker", &args(accepted), &offline_read_only).is_ok(),
                "{accepted:?} must be accepted without network"
            );
        }

        // `podman` shares docker's argument patterns.
        assert!(validate_args("podman", &args(&["ps", "-a"]), &offline_read_only).is_ok());
        assert!(validate_args("podman", &args(&["run", "alpine"]), &online_writable).is_err());

        // Reaching a registry needs network, and writes need write access.
        assert!(validate_args("docker", &args(&["search", "alpine"]), &offline_read_only).is_err());
        assert!(validate_args("docker", &args(&["search", "alpine"]), &online_read_only).is_ok());
        assert!(validate_args("docker", &args(&["pull", "alpine"]), &offline_writable).is_err());
        assert!(validate_args("docker", &args(&["pull", "alpine"]), &online_writable).is_ok());
        assert!(validate_args("docker", &args(&["stop", "web"]), &online_read_only).is_err());
        assert!(validate_args("docker", &args(&["stop", "web"]), &online_writable).is_ok());

        for blocked in [
            // Runs arbitrary code, mounts host paths, or reads and writes files.
            [
                "run",
                "--rm",
                "-v",
                "/:/host",
                "alpine",
                "cat",
                "/host/etc/passwd",
            ]
            .as_slice(),
            ["exec", "web", "sh"].as_slice(),
            ["build", "."].as_slice(),
            ["cp", "web:/etc/passwd", "."].as_slice(),
            ["save", "-o", "image.tar", "alpine"].as_slice(),
            ["load", "-i", "image.tar"].as_slice(),
            // Registry credentials and publishing.
            ["login"].as_slice(),
            ["push", "me/image"].as_slice(),
            // Removing the user's state, or starting whole stacks.
            ["rm", "web"].as_slice(),
            ["rmi", "alpine"].as_slice(),
            ["system", "prune", "-a"].as_slice(),
            // `inspect` prints a container's environment, which can hold secrets.
            ["inspect", "web"].as_slice(),
            ["compose", "up"].as_slice(),
            ["compose", "config"].as_slice(),
            // Global flags reach another host, `-f` follows forever.
            ["ps", "--host", "tcp://evil:2375"].as_slice(),
            ["-H", "tcp://evil:2375", "ps"].as_slice(),
            ["logs", "-f", "api"].as_slice(),
            ["stats", "api"].as_slice(),
        ] {
            assert!(
                validate_args("docker", &args(blocked), &online_writable).is_err(),
                "{blocked:?} must be rejected"
            );
        }
    }

    #[test]
    fn ssh_reads_public_material_only() {
        let args = |words: &[&str]| -> Vec<String> {
            words.iter().map(|word| (*word).to_owned()).collect()
        };
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("key.pub"), "test public key").unwrap();
        std::fs::write(root.join("known_hosts"), "test known hosts").unwrap();
        let offline = Policy::read_only([root.clone()]);

        for accepted in [
            ["ssh", "-G", "github.com"].as_slice(),
            ["ssh-keygen", "-l", "-f", "key.pub"].as_slice(),
            ["ssh-keygen", "-l", "-f", "key.pub", "-E", "md5"].as_slice(),
            ["ssh-keygen", "-F", "github.com", "-f", "known_hosts"].as_slice(),
        ] {
            let (cmd, rest) = accepted.split_first().unwrap();
            assert!(
                super::validate_args(cmd, &args(rest), &offline, &root).is_ok(),
                "{accepted:?} must be accepted"
            );
        }

        for blocked in [
            // A plain `ssh` would run the login shell on the remote host.
            ["ssh", "github.com"].as_slice(),
            ["ssh", "-G", "github.com", "-o", "ProxyCommand=sh"].as_slice(),
            ["ssh", "-G", "github.com", "-F", "elsewhere"].as_slice(),
            ["ssh", "-L", "8080:localhost:80", "github.com"].as_slice(),
            ["ssh-keygen", "-l"].as_slice(),
            ["ssh-keygen", "-F", "github.com"].as_slice(),
            ["ssh-keygen", "-l", "-f", "missing.pub"].as_slice(),
            ["ssh-keygen", "-l", "-f", "."].as_slice(),
            ["ssh-keygen", "-F", "github.com", "-f", "missing"].as_slice(),
            ["ssh-keygen", "-F", "github.com", "-f", "."].as_slice(),
            ["ssh-keygen", "-p", "-f", "key"].as_slice(),
            ["ssh-keygen", "-y", "-f", "key"].as_slice(),
            ["ssh-keygen", "-R", "github.com"].as_slice(),
            ["ssh-keygen", "-l", "-f", "key", "-E"].as_slice(),
        ] {
            let (cmd, rest) = blocked.split_first().unwrap();
            assert!(
                super::validate_args(cmd, &args(rest), &offline, &root).is_err(),
                "{blocked:?} must be rejected"
            );
        }

        // Commands that ship files off the machine stay unblessed.
        for cmd in ["scp", "sftp", "rsync", "ssh-copy-id", "ssh-add"] {
            assert!(
                validate_args(cmd, &args(&["x"]), &offline).is_err(),
                "{cmd}"
            );
        }
    }

    #[test]
    fn gist_clone_requires_a_new_writable_destination_and_rejects_git_flags() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("workspace");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("existing")).unwrap();
        std::fs::write(root.join("file"), "content").unwrap();
        let policy = Policy::workspace_write([root.clone()]).allow_network(true);
        let accepts = |words: &[&str]| {
            let args = words
                .iter()
                .map(|word| (*word).to_owned())
                .collect::<Vec<_>>();
            super::validate_args("gh", &args, &policy, &root).is_ok()
        };
        assert!(accepts(&["gist", "clone", "abc", "new"]));
        assert!(accepts(&["gist", "clone", "abc", "./--verbose"]));
        for blocked in [
            vec!["gist", "clone", "abc"],
            vec!["gist", "clone", "abc", "existing"],
            vec!["gist", "clone", "abc", "file"],
            vec!["gist", "clone", "abc", "../outside"],
            vec!["gist", "clone", "abc", ".git/config"],
            vec!["gist", "clone", "abc", "--", "--verbose"],
            vec!["gist", "clone", "abc", "--", "--depth=1"],
            vec!["gist", "clone", "abc", "new", "--", "--verbose"],
        ] {
            assert!(!accepts(&blocked), "{blocked:?} must be rejected");
        }
        let outside = base.join("outside");
        assert!(!accepts(&[
            "gist",
            "clone",
            "abc",
            outside.to_str().unwrap()
        ]));
        #[cfg(unix)]
        {
            std::fs::create_dir(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
            std::os::unix::fs::symlink(root.join("absent"), root.join("dangling")).unwrap();
            assert!(!accepts(&["gist", "clone", "abc", "escape/new"]));
            assert!(!accepts(&["gist", "clone", "abc", "dangling"]));
        }
        assert!(usage_lines("gh")
            .unwrap()
            .contains(&"gh gist clone <gist> <directory>".to_owned()));
    }

    #[test]
    fn ssh_keygen_rejects_unreadable_paths_including_links_outside_the_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("workspace");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(base.join("outside.pub"), "test public key").unwrap();
        let policy = Policy::new(ReadMode::Workspace, WriteMode::Denied, [root.clone()]);
        let accepts = |mode: &[&str], file: &str| {
            let args = mode
                .iter()
                .copied()
                .chain(["-f", file])
                .map(str::to_owned)
                .collect::<Vec<_>>();
            super::validate_args("ssh-keygen", &args, &policy, &root).is_ok()
        };
        for mode in [&["-l"][..], &["-F", "github.com"][..]] {
            assert!(!accepts(mode, "../outside.pub"));
            assert!(!accepts(mode, base.join("outside.pub").to_str().unwrap()));
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(base.join("outside.pub"), root.join("escape.pub")).unwrap();
            assert!(!accepts(&["-l"], "escape.pub"));
            assert!(!accepts(&["-F", "github.com"], "escape.pub"));
        }
    }

    #[test]
    fn git_remote_access_is_limited_to_refs_and_the_current_branch() {
        let args = |words: &[&str]| -> Vec<String> {
            words.iter().map(|word| (*word).to_owned()).collect()
        };
        let roots = [PathBuf::from("/workspace")];
        let online_read_only = Policy::read_only(roots.clone()).allow_network(true);
        let offline_read_only = Policy::read_only(roots.clone());
        let online_writable = Policy::workspace_write(roots).allow_network(true);

        assert!(validate_args("git", &args(&["ls-remote", "origin"]), &online_read_only).is_ok());
        assert!(validate_args(
            "git",
            &args(&["ls-remote", "origin", "--heads"]),
            &online_read_only
        )
        .is_ok());
        assert!(validate_args("git", &args(&["ls-remote", "origin"]), &offline_read_only).is_err());

        assert!(validate_args("git", &args(&["fetch"]), &online_writable).is_ok());
        assert!(validate_args("git", &args(&["push"]), &online_writable).is_ok());
        assert!(validate_args("git", &args(&["fetch"]), &online_read_only).is_err());
        assert!(validate_args("git", &args(&["push"]), &online_read_only).is_err());

        for blocked in [
            // A refspec argument can delete a remote branch.
            ["push", "origin", "main"].as_slice(),
            ["push", "origin", ":main"].as_slice(),
            ["push", "--force"].as_slice(),
            ["push", "--delete", "origin", "main"].as_slice(),
            // Any other remote write or configuration injection.
            ["fetch", "--all"].as_slice(),
            ["fetch", "origin"].as_slice(),
            ["-c", "core.sshCommand=sh", "fetch"].as_slice(),
            ["clone", "git@github.com:o/r"].as_slice(),
        ] {
            assert!(
                validate_args("git", &args(blocked), &online_writable).is_err(),
                "{blocked:?} must be rejected"
            );
        }
    }

    #[test]
    fn the_spec_names_the_commands_the_allow_list_blesses() {
        let commands = supported_commands();
        assert_eq!(commands, "gh, docker, podman, git, ssh, ssh-keygen");
        assert!(blessed_cmd_spec().description().contains(&commands));
    }

    #[test]
    fn help_renders_one_invocation_per_line() {
        let patterns = parse_patterns(
            r#"[
              {"cmd": "list", "allowed_args": [
                {"id": "state", "long": "state", "short": "s"},
                {"id": "quiet", "long": "quiet", "flag": true}
              ]},
              {"cmd": "view", "allowed_args": [
                {"id": "target", "required": true},
                {"id": "comments", "long": "comments", "short": "c", "flag": true}
              ]},
              {"allowed_args": [
                {"id": "print-config", "short": "G", "flag": true, "required": true},
                {"id": "host", "required": true}
              ]}
            ]"#,
        );

        let mut lines = Vec::new();
        for pattern in &patterns {
            pattern.usage(&["gh".to_owned()], &mut lines);
        }

        assert_eq!(
            lines,
            [
                "gh list [--state (-s) ARG] [--quiet]",
                "gh view <target> [--comments (-c)]",
                "gh -G <host>",
            ]
        );
    }

    #[test]
    fn help_text_carries_the_notation_legend() {
        let text = help_text("gh").unwrap();
        let mut lines = text.lines();

        assert_eq!(lines.next(), Some("Allowed arguments:"));
        assert_eq!(
            lines.next(),
            Some(
                "Notation: [...] optional, (...) short flag, ARG takes a value, <name> positional."
            )
        );
        assert!(lines.next().unwrap().starts_with("gh "));
        assert!(help_text("cargo").is_err());
    }

    #[test]
    fn help_lists_the_builtin_invocations() {
        let lines = usage_lines("gh").unwrap();
        assert!(!lines.is_empty());
        assert!(lines.iter().all(|line| line.starts_with("gh ")));
        assert!(lines.contains(&"gh pr view [<target>] [--comments (-c)] [--json ARG]".to_owned()));

        // An alias renders under the name the caller asked for.
        let docker = usage_lines("docker").unwrap();
        let podman = usage_lines("podman").unwrap();
        assert_eq!(podman.len(), docker.len());
        for (podman, docker) in podman.iter().zip(&docker) {
            assert_eq!(podman.replacen("podman", "docker", 1), *docker);
        }

        assert_eq!(usage_lines("ssh").unwrap(), ["ssh -G <host>"]);
        assert_eq!(
            usage_lines("ssh-keygen").unwrap(),
            ["ssh-keygen -l -f ARG [-E ARG]", "ssh-keygen -F ARG -f ARG"]
        );

        let err = usage_lines("cargo").unwrap_err().to_string();
        assert!(err.contains("not blessed"), "{err}");
        assert!(err.contains("gh, docker, podman"), "{err}");
    }

    #[test]
    fn aliases_are_optional() {
        let entry: AllowListEntry = serde_json::from_str(r#"{"cmd": "gh", "rules": []}"#).unwrap();
        assert!(entry.aliases.is_empty());
        let entry: AllowListEntry =
            serde_json::from_str(r#"{"cmd": "docker", "aliases": ["podman"], "rules": []}"#)
                .unwrap();
        assert!(entry.aliases.contains("podman"));
    }

    #[test]
    fn builtin_allow_list_parses() {
        assert!(!ALLOW_LIST.is_empty());
    }

    #[test]
    fn every_builtin_pattern_builds_a_valid_parser() {
        // A clap misconfiguration (duplicate short, missing long, bad
        // positional order) panics when the parser is built, i.e. on the first
        // tool call rather than here.
        for entry in ALLOW_LIST.iter() {
            for rule in &entry.rules {
                for pattern in &rule.patterns {
                    pattern.parser().build();
                }
            }
        }
    }

    #[test]
    fn blessed_commands_keep_away_from_secrets_and_credentials() {
        let args = |words: &[&str]| -> Vec<String> {
            words.iter().map(|word| (*word).to_owned()).collect()
        };
        let writable = Policy::workspace_write([PathBuf::from("/workspace")]).allow_network(true);

        for blocked in [
            // Authentication, tokens and arbitrary API calls.
            ["auth", "token"].as_slice(),
            ["auth", "status"].as_slice(),
            ["api", "user"].as_slice(),
            ["config", "get", "hosts.yml"].as_slice(),
            ["extension", "install", "x"].as_slice(),
            // Flags that read a local file (and upload or print it).
            ["pr", "create", "--title", "t", "--body-file", "notes.md"].as_slice(),
            ["issue", "comment", "12", "-b", "hi", "-F", "notes.md"].as_slice(),
            ["gist", "create", "notes.md"].as_slice(),
            ["gist", "edit", "1234", "--add", "notes.md"].as_slice(),
            // `--jq` can print the environment, `--editor` runs `$EDITOR`.
            ["pr", "view", "12", "--jq", "env.SAKANA_API_KEY"].as_slice(),
            ["pr", "comment", "12", "--editor"].as_slice(),
            ["pr", "view", "12", "--web"].as_slice(),
            // Reaching another repository, host or path.
            ["pr", "list", "-R", "other/repo"].as_slice(),
            ["issue", "develop", "12", "--branch-repo", "other/repo"].as_slice(),
            ["pr", "checkout", "12", "--worktree", "/tmp/x"].as_slice(),
            // Destructive or privilege-escalating subcommands and flags.
            ["issue", "delete", "12", "--yes"].as_slice(),
            ["issue", "transfer", "12", "other/repo"].as_slice(),
            ["pr", "merge", "12", "--admin"].as_slice(),
            ["pr", "merge", "12", "--delete-branch"].as_slice(),
        ] {
            assert!(
                validate_args("gh", &args(blocked), &writable).is_err(),
                "{blocked:?} must be rejected"
            );
        }

        // Reading the project stays available, and so do ordinary writes.
        for accepted in [
            ["issue", "view", "12", "--comments"].as_slice(),
            ["discussion", "list", "--state", "open"].as_slice(),
            ["gist", "view", "abc", "--files"].as_slice(),
            ["pr", "checks", "12", "--json", "name,bucket"].as_slice(),
            ["pr", "review", "12", "--approve", "-b", "LGTM"].as_slice(),
            ["pr", "comment", "12", "-b", "thanks"].as_slice(),
            ["pr", "merge", "12", "--squash"].as_slice(),
            ["pr", "create", "--fill"].as_slice(),
        ] {
            assert!(
                validate_args("gh", &args(accepted), &writable).is_ok(),
                "{accepted:?} must be accepted"
            );
        }
    }

    #[test]
    fn write_commands_need_workspace_write_access() {
        let args = |words: &[&str]| -> Vec<String> {
            words.iter().map(|word| (*word).to_owned()).collect()
        };
        let roots = [PathBuf::from("/workspace")];
        let read_only = Policy::read_only(roots.clone()).allow_network(true);
        let writable = Policy::workspace_write(roots).allow_network(true);

        assert!(validate_args("gh", &args(&["pr", "view", "12"]), &read_only).is_ok());
        assert!(
            validate_args("gh", &args(&["pr", "merge", "12", "--squash"]), &read_only).is_err()
        );
        assert!(validate_args("gh", &args(&["issue", "close", "12"]), &read_only).is_err());
        assert!(validate_args("gh", &args(&["pr", "merge", "12", "--squash"]), &writable).is_ok());
        assert!(validate_args("gh", &args(&["issue", "close", "12"]), &writable).is_ok());
    }
}
