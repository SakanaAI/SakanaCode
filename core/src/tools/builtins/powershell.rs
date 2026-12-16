//! `@std/powershell` — Windows shell execution. Windows has no process sandbox,
//! so confined permission modes must refuse execution rather than run unsandboxed.

use std::process::Stdio;
use std::sync::Arc;

use anyhow::Context;
use base64::Engine as _;
use path_clean::PathClean;

use super::process_output::read_capped;
use super::BuiltinModule;
use crate::client::protocol::ToolSpec;
use crate::constants::tool::CAPTURE_MAX_BYTES;
use crate::process_tree::ProcessTree;
use crate::sandbox;
use crate::tools::macros::define_tool;
use crate::tools::registry::ModuleSpec;
use crate::tools::tooldefs::{ToolImpl, ToolOutput};
use crate::tools::ToolCapability;

pub(super) struct PowerShellModule;

impl BuiltinModule for PowerShellModule {
    fn spec(&self) -> ModuleSpec {
        ModuleSpec::new(
            "@std/powershell",
            "PowerShell",
            "Run Windows PowerShell commands (requires Full Access; Windows has no process sandbox).",
            true,
        )
    }

    fn tools(&self) -> Vec<(ToolSpec, Arc<ToolImpl>, Vec<ToolCapability>)> {
        vec![(
            powershell_spec(),
            ToolImpl::from_async_fn(powershell),
            vec![ToolCapability::ProcessExec],
        )]
    }
}

define_tool!(
    name = "powershell",
    description = "Run a Windows PowerShell command and return its stdout/stderr and exit code. Requires Full Access: Windows has no process sandbox, so Read Only and Workspace Write cannot execute commands.",
    args = {
        command: String => ( type = "string", description = "PowerShell script to execute (not Bash syntax)." ),
        workdir: Option<String> => (
            type = "string",
            description = "Working directory, relative to the session directory or absolute. Defaults to the session directory."
        ),
        timeout_ms: Option<u64> => (
            type = "integer",
            description = "Time limit in milliseconds (default 600000; max 1800000). On expiry the shell process is killed."
        ),
    },
    required = ["command"],
    spec_fn = powershell_spec,
    async fn powershell(args, cwd, policy, cancel) {
        let workdir = args
            .workdir
            .map_or_else(|| cwd.clone(), |w| cwd.join(&w).clean());

        // sandbox::command refuses confined modes on Windows. Do not bypass
        // that guard merely because powershell.exe is available on the host.
        let mut cmd = sandbox::command(&policy, &workdir, "powershell.exe")?;
        // -EncodedCommand is UTF-16LE Base64, so quotes and multiline/non-ASCII
        // scripts survive the Windows process command-line quoting intact.
        let script = format!(
            "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); {}",
            args.command
        );
        let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-OutputFormat", "Text", "-EncodedCommand"])
            .arg(encoded)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // A GUI launch must not flash a console window for each tool call.
        use std::os::windows::process::CommandExt as _;
        cmd.as_std_mut().creation_flags(0x0800_0000); // CREATE_NO_WINDOW

        let started = std::time::Instant::now();
        let mut child = cmd.spawn().context("spawn powershell.exe")?;
        // Dropped on cancel or timeout: kills everything the script started.
        let tree = ProcessTree::of(&child);
        let timeout =
            std::time::Duration::from_millis(args.timeout_ms.unwrap_or(600_000).min(1_800_000));
        let run = async {
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let (stdout, stderr, status) = tokio::join!(
                read_capped(stdout, CAPTURE_MAX_BYTES),
                read_capped(stderr, CAPTURE_MAX_BYTES),
                child.wait(),
            );
            anyhow::Ok((
                stdout.context("read stdout")?,
                stderr.context("read stderr")?,
                status.context("powershell.exe")?,
            ))
        };
        let (stdout, stderr, status) = tokio::select! {
            _ = cancel.cancelled() => anyhow::bail!("cancelled"),
            res = tokio::time::timeout(timeout, run) => match res {
                Ok(r) => r?,
                Err(_) => anyhow::bail!("command timed out after {}s", timeout.as_secs()),
            },
        };
        tree.release();
        let code = status.code().unwrap_or(-1);
        Ok(ToolOutput {
            // Keep the same transcript header as bash for replay and the UI.
            output: format!(
                "exit code {code}\nelapsed {:.1}s\n{}{}",
                started.elapsed().as_secs_f64(),
                stdout.render("stdout"),
                stderr.render("stderr"),
            ),
            exit_code: Some(code),
            used: Vec::new(),
            images: Vec::new(),
            approval: None,
        })
    }
);

#[cfg(test)]
mod tests {
    use super::super::testing::{cwd, nocancel, nopolicy, tool_args};
    use super::*;

    use crate::agent::AgentState;
    use crate::client::LlmClient;
    use crate::policy::Policy;
    use tokio_util::sync::CancellationToken;

    async fn run(command: &str, policy: &Policy) -> anyhow::Result<ToolOutput> {
        let args = serde_json::json!({ "command": command }).to_string();
        powershell(tool_args(
            &args,
            &cwd(),
            policy,
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
    }

    #[tokio::test]
    async fn confined_modes_fail_closed() {
        for policy in [Policy::read_only([cwd()]), Policy::workspace_write([cwd()])] {
            let error = run("Write-Output 'should not execute'", &policy)
                .await
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("this permission mode needs a kernel sandbox"),
                "{error:#}"
            );
        }
    }

    #[tokio::test]
    async fn runs_unicode_script_and_reports_exit_code() {
        let output = run("Write-Output '日本語'", &nopolicy()).await.unwrap();
        assert_eq!(output.exit_code, Some(0));
        assert!(output.output.contains("日本語"), "{}", output.output);
        assert!(output.output.starts_with("exit code 0\nelapsed "));

        let failed = run("exit 7", &nopolicy()).await.unwrap();
        assert_eq!(failed.exit_code, Some(7));
    }

    #[tokio::test]
    async fn workdir_resolves_relative_to_session() {
        let directory = tempfile::tempdir().unwrap();
        let child = directory.path().join("subdir");
        std::fs::create_dir(&child).unwrap();
        let args = serde_json::json!({ "command": "(Get-Location).Path", "workdir": "subdir" })
            .to_string();
        let output = powershell(tool_args(
            &args,
            directory.path(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        assert_eq!(output.exit_code, Some(0));
        let actual = output.output.lines().nth(2).unwrap().trim();
        assert_eq!(
            std::fs::canonicalize(actual).unwrap(),
            std::fs::canonicalize(child).unwrap()
        );
    }

    #[tokio::test]
    async fn captured_output_is_bounded() {
        let command = format!("[Console]::Write('x' * {})", CAPTURE_MAX_BYTES + 100);
        let output = run(&command, &nopolicy()).await.unwrap();
        assert!(output.output.contains("[stdout capture capped:"));
        assert!(output.output.len() <= CAPTURE_MAX_BYTES + 256);
    }

    #[tokio::test]
    async fn cancellation_stops_a_running_command() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = powershell(tool_args(
            r#"{"command":"Start-Sleep -Seconds 30"}"#,
            &cwd(),
            &nopolicy(),
            &cancel,
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await;
        assert!(result.unwrap_err().to_string().contains("cancelled"));
    }

    #[tokio::test]
    async fn timeout_stops_a_running_command() {
        let result = powershell(tool_args(
            r#"{"command":"Start-Sleep -Seconds 30","timeout_ms":200}"#,
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await;
        assert!(result.unwrap_err().to_string().contains("timed out"));
    }

    #[tokio::test]
    async fn missing_command_is_rejected() {
        let result = powershell(tool_args(
            "{}",
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await;
        assert!(result.is_err());
    }
}
