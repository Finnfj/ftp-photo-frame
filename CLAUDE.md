# ftp-photo-frame

A fork of [Caleb9/syno-photo-frame](https://github.com/Caleb9/syno-photo-frame).
`origin` is `Finnfj/ftp-photo-frame`; `upstream` is the original project.

## Agent skills

### Issue tracker

Issues live as GitHub issues on the fork, `Finnfj/ftp-photo-frame` (never upstream
`Caleb9/syno-photo-frame`), driven through the `gh` CLI.
See `docs/agents/issue-tracker.md`.

A commit that finishes an issue ends with `Closes #<n>`; one that does part of it says
`Part of #<n>`.

### Triage labels

The five canonical triage roles, each label string equal to its name
(`needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`).
See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: `GLOSSARY.md` and `docs/adr/` at the repo root, both created lazily.
See `docs/agents/domain.md`.

`docs/research/` holds evidence gathered before a decision: notes that cite primary sources
and decide nothing. An ADR decides; a research note is what it was decided against.

## Checks and CI

Run checks from Windows through `scripts/wsl-check.sh` (usage in its header); its `RESULT` lines
are the status to trust. CI runs `ubuntu-latest`, a newer Ubuntu than WSL, so a green WSL run is
not a green CI run: push the branch, run `gh workflow run CI --ref <branch>`, and see it green
before fast-forwarding `main`.
