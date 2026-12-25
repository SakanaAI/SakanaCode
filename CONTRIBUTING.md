# Contributing to Sakana Code

[English](CONTRIBUTING.md) | [日本語](CONTRIBUTING_JA.md)

We welcome issues and pull requests, but we make no commitment to review,
respond to, or merge any contribution. We only process what aligns with our
current priorities, and we may merge a PR directly, close it without review,
or adapt it in an internal change. Please do not include secrets or private
data in an issue or PR.

Before starting work, open an issue and wait for a maintainer to confirm it is
in scope.

## AI-assisted contributions and self-review

AI tools are welcome, but responsibility for a contribution remains with the
person submitting it. Before opening a PR or requesting review:

- Read and self-review the complete diff, including commit messages and
  documentation.
- Understand and be able to explain the change, its motivation, and its
  limitations. Do not submit code you cannot explain.
- Ensure that the code and documentation follow this repository's conventions.
  Accurately describe the tests you ran and anything that remains untested.
- For bug reports and fixes, describe the observed impact and the affected
  users or workflows. Distinguish observed behavior from hypotheses.
- Write or carefully curate the PR summary. Explain concisely why the change
  is worthwhile.
- Mark incomplete or unreviewed AI-generated work as a draft. Do not request
  maintainer review until it is ready.

Contributions that do not meet these expectations may be closed without review.

## Issues and triage

Bug reports and feature requests use the issue forms in this repository. New
issues and external pull requests are labeled `needs-triage` and reviewed by
the maintainer on triage duty on a best-effort basis.

If we need more information, a maintainer adds the `needs-info` label. An issue
that waits on a reply for 7 days is closed automatically, and you can reopen it
at any time. Do not include secrets or private data, and do not report security
vulnerabilities in an issue (see [SECURITY.md](SECURITY.md)).

## Pull requests

- Link the confirmed issue.
- Keep changes focused and explain how you tested them.
- Add third-party code or assets only if their licenses permit use and
  redistribution with Sakana Code. Identify each component's source, version,
  license, and required notices in the PR.
- Sign off every non-merge commit (`git commit -s`).

## Contributor badge

When a contributor's first pull request is merged, automation posts a comment
on the pull request with a copy-ready Sakana Code contributor badge
([SVG](assets/sakana-code-contributor.svg),
[2x PNG](assets/sakana-code-contributor@2x.png)) for their GitHub profile or
project README. Issues do not earn a badge. Bot accounts are skipped, and a
maintainer can add the `no-badge` label before merging to opt a pull request
out.

## License and DCO

By submitting your own work, you agree that it is licensed under the
[Apache License, Version 2.0](LICENSE) (third-party components retain their own
licenses) and certify the statements in the
[Developer Certificate of Origin, version 1.1](https://developercertificate.org/)
by adding a `Signed-off-by: Your Name <you@example.com>` trailer matching the
commit author to every non-merge commit (this does not assign your copyright to
Sakana AI). If your employer may own the work, confirm that you are authorized
to submit it before opening a PR.

## Security

Do not report vulnerabilities in public issues or PRs. See
[SECURITY.md](SECURITY.md).
