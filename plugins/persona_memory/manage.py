#!/usr/bin/env python3
"""Manage the Markdown files read by the Sakana Code persona-memory plugin."""

from __future__ import annotations

import argparse
import os
import re
import shlex
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

MAX_PROFILE_BYTES = 16 * 1024
TEMPLATE = """# Persona and long-term memory

## Persona

<!-- Stable response style and collaboration preferences. -->

## Memory

<!-- Durable notes saved only at your explicit request. -->
"""


def profile_path(scope: str, *, cwd: Path | None = None, home: Path | None = None) -> Path:
    """Return the only supported destination for a user or project profile."""
    if scope == "global":
        return (home or Path.home()) / ".sakana" / "persona.md"
    if scope == "project":
        return (cwd or Path.cwd()) / "PERSONA.md"
    raise ValueError(f"unknown scope: {scope}")


def _section_bounds(lines: list[str], title: str) -> tuple[int, int] | None:
    expected = f"## {title}".casefold()
    for start, line in enumerate(lines):
        if line.strip().casefold() != expected:
            continue
        end = next(
            (
                index
                for index in range(start + 1, len(lines))
                if re.match(r"^##\s+", lines[index])
            ),
            len(lines),
        )
        return start, end
    return None


def append_memory(markdown: str, text: str) -> str:
    """Append a single Markdown bullet to the final `## Memory` section."""
    text = text.strip()
    if not text:
        raise ValueError("memory text must not be empty")

    markdown = markdown if markdown.strip() else TEMPLATE
    lines = markdown.rstrip().splitlines()
    bounds = _section_bounds(lines, "Memory")
    entry_lines = text.splitlines()
    entry = "\n".join([f"- {entry_lines[0]}", *(f"  {line}" for line in entry_lines[1:])])

    if bounds is None:
        lines.extend(["", "## Memory", "", entry])
        return "\n".join(lines).rstrip() + "\n"

    start, end = bounds
    section_text = "\n".join(lines[start + 1 : end])
    if entry in [block.strip() for block in section_text.split("\n\n")]:
        return "\n".join(lines).rstrip() + "\n"

    while end > start + 1 and not lines[end - 1].strip():
        end -= 1
    lines[end:end] = ["", entry]
    return "\n".join(lines).rstrip() + "\n"


def _validate_size(content: str) -> bytes:
    encoded = content.encode("utf-8")
    if len(encoded) > MAX_PROFILE_BYTES:
        raise ValueError(
            f"profile would exceed {MAX_PROFILE_BYTES} bytes; shorten it before saving"
        )
    return encoded


def atomic_write(path: Path, content: str, *, private: bool) -> None:
    """Atomically replace a profile, keeping personal files owner-readable only."""
    if path.is_symlink():
        raise ValueError(f"refusing to replace symlink: {path}")
    encoded = _validate_size(content)
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700 if private else 0o755)

    mode = 0o600
    if path.exists() and not private:
        mode = stat.S_IMODE(path.stat().st_mode)

    fd, temporary_name = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
    temporary = Path(temporary_name)
    try:
        os.fchmod(fd, mode)
        with os.fdopen(fd, "wb") as output:
            output.write(encoded)
            output.flush()
            os.fsync(output.fileno())
        os.replace(temporary, path)
    except BaseException:
        try:
            os.close(fd)
        except OSError:
            pass
        temporary.unlink(missing_ok=True)
        raise


def _read_profile(path: Path) -> str:
    if path.is_symlink():
        raise ValueError(f"refusing to read symlink: {path}")
    if not path.exists():
        return ""
    content = path.read_text(encoding="utf-8")
    _validate_size(content)
    return content


def _open_editor(path: Path) -> None:
    if path.is_symlink():
        raise ValueError(f"refusing to edit symlink: {path}")
    editor = os.environ.get("VISUAL") or os.environ.get("EDITOR") or "vi"
    command = shlex.split(editor)
    if not command:
        raise ValueError("VISUAL/EDITOR is empty")
    result = subprocess.run([*command, str(path)], check=False)
    if result.returncode != 0:
        raise ValueError(f"editor exited with status {result.returncode}")
    if path.is_symlink():
        raise ValueError(f"refusing to keep symlink: {path}")
    _validate_size(path.read_text(encoding="utf-8"))
    if path.parent.name == ".sakana":
        path.chmod(0o600)


def _warn_custom_home(scope: str) -> None:
    custom_home = os.environ.get("SAKANA_HOME")
    if scope != "global" or not custom_home:
        return
    expected = (Path.home() / ".sakana").resolve()
    configured = Path(custom_home).expanduser().resolve()
    if configured != expected:
        print(
            "Warning: this plugin reads the default ~/.sakana path; "
            "a custom SAKANA_HOME is not exposed to middleware.",
            file=sys.stderr,
        )


def run(args: argparse.Namespace) -> int:
    path = profile_path(args.scope)
    private = args.scope == "global"
    _warn_custom_home(args.scope)

    if args.action == "show":
        try:
            content = _read_profile(path)
        except (OSError, UnicodeError, ValueError) as error:
            print(f"Cannot read {path}: {error}", file=sys.stderr)
            return 1
        print(content, end="" if content.endswith("\n") else "\n") if content else print(
            f"No saved profile at {path}"
        )
        return 0

    if args.action == "edit":
        try:
            if not path.exists():
                atomic_write(path, TEMPLATE, private=private)
            _open_editor(path)
        except (OSError, UnicodeError, ValueError) as error:
            print(f"Cannot edit {path}: {error}", file=sys.stderr)
            return 1
        print(f"Updated {path}")
        return 0

    if args.action == "remember":
        try:
            content = _read_profile(path)
            updated = append_memory(content, args.text)
            if updated == content:
                print("That note is already present.")
                return 0
            atomic_write(path, updated, private=private)
        except (OSError, UnicodeError, ValueError) as error:
            print(f"Cannot update {path}: {error}", file=sys.stderr)
            return 1
        print(f"Saved memory to {path}")
        return 0

    if args.action == "clear":
        if not args.yes:
            answer = input(f"Delete the saved profile at {path}? [y/N] ").strip().lower()
            if answer not in {"y", "yes"}:
                print("Cancelled.")
                return 0
        try:
            if path.is_symlink():
                raise ValueError(f"refusing to remove symlink: {path}")
            path.unlink(missing_ok=True)
        except (OSError, ValueError) as error:
            print(f"Cannot clear {path}: {error}", file=sys.stderr)
            return 1
        print(f"Cleared {path}")
        return 0

    raise AssertionError(f"unsupported action: {args.action}")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--scope",
        choices=("global", "project"),
        default="project",
        help="where to store the profile (default: project)",
    )
    commands = parser.add_subparsers(dest="action", required=True)
    commands.add_parser("show", help="print the saved profile")
    commands.add_parser("edit", help="open the profile in VISUAL or EDITOR")
    remember = commands.add_parser("remember", help="append one durable memory note")
    remember.add_argument("text", help="the note to store")
    clear = commands.add_parser("clear", help="delete the selected profile")
    clear.add_argument("--yes", action="store_true", help="skip the confirmation prompt")
    return parser


if __name__ == "__main__":
    raise SystemExit(run(build_parser().parse_args()))
