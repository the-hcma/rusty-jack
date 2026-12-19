# AGENTS.md — Ground Rules for Rusty Jack

This file defines the standards for all contributors (human or AI) working on this codebase. Every change must comply with these rules before it is considered complete.

---

## Project

Rust CLI (`rusty-jack`) for macOS audio routing.

- Binary command: `rusty-jack`.
- Main purpose: keep macOS audio routed to a preferred HDMI, DisplayPort, dock, or line-out device so external-display audio can be controlled through the keyboard volume keys when an eqMac-style virtual volume layer is available.
- ScalarWebAPI-compatible speaker support: can wake ScalarWebAPI-compatible devices attached to a Mac output when that output is selected or when daemon activity triggers fire.
- Config env: `RUSTY_JACK_CONFIG`; legacy alias: `HDMI_SOUND_CONTROLLER_CONFIG`.
- Default config: `~/.config/rusty-jack/config.json`.
- Do not commit local config files, private hostnames, secrets, logs, or machine-specific plist files.

---

## Session Startup

- At the **start of every agent session**, before acting from assumed conventions, read this `AGENTS.md` in full, then read every `alwaysApply: true` rule under `.agents/rules/*.md` (plus any whose `globs` match files you will touch) — `AGENTS.md` and `.agents/rules/` together are the contract (`.cursor/rules/*.mdc` are Cursor injection shims only). `CLAUDE.md` (a `@AGENTS.md` import), `.github/copilot-instructions.md` and `.github/instructions/agents-rules.instructions.md` are thin shims so Claude Code and Copilot reach the same guidance.
- Markdown files you commit, this one included, use one physical line per paragraph, list item and blockquote, with no hard line breaks (see `.agents/rules/github-content-formatting.md`).

Before creating any branch or writing code, initialize the session from the repository root using [repository-helpers](https://github.com/the-hcma/repository-helpers):

```bash
~/work/ai/repository-helpers/scripts/dev/start-development --refresh
~/work/ai/repository-helpers/scripts/dev/start-development --worktree <stack-name> --no-interactive
```

- **`--refresh`** (first): syncs via the stacking backend selected by `.github/stacking-tool` (see `.cursor/rules/stacking-tool.mdc`), prunes merged worktrees and branches, pulls latest `main`, then exits.
- **plain / `--worktree`** (second): repeats sync/cleanup, then creates or resumes a worktree under `.worktrees/<stack-name>-wt`.
- AI agents must always pass **`--no-interactive`** and an explicit **`--worktree`** name.
- Do not manually create worktrees or run stacking sync outside `start-development` — it is the single entry point for new work.
- After `start-development` finishes, **`cd` into the stack worktree** (`.worktrees/<stack-name>-wt`) before any other work. Do not stay in the primary clone.

### Main worktree is off-limits (agents)

The **primary clone** (repo root — first entry in `git worktree list`, usually on branch `main`) is the **main worktree**. Treat it as **read-only** unless the user explicitly authorizes touching it in the current conversation.

**Never on the main worktree** (without explicit user authorization):

- Edit, create, or delete source files, config, or lockfiles
- Run `cargo build`, `cargo test`, or other mutating toolchain commands
- Run `dep-updater` with `--dir` pointing at the primary clone (it may fast-forward `main` and mutate git state)
- Run `gh stack …`, commits, checkouts, or other git write operations
- Leave uncommitted changes, stray branches, or detached HEAD state

**Always** do implementation, investigation that mutates state, and validation in a **stack worktree** under `.worktrees/<stack-name>-wt`. Pass that path to tools (`--dir`, `cd`, etc.).

`start-development` may update the main worktree for environment sync only; that is not permission to work there. If you need to inspect `main` without changing it, use read-only commands (`git log`, `git show`, `gh pr view`) or a **detached temporary worktree** — not the primary clone.

---

## Language & Runtime

- Rust 1.85+ (`rust-version` in `Cargo.toml`).
- macOS 12+ only for real CoreAudio behavior.
- Build/test jobs run on macOS runners; non-macOS stubs only support editor and limited CI wiring checks.
- Keep dependencies in `Cargo.toml`; commit `Cargo.lock`.
- Avoid `unsafe`; the repo has `unsafe_code = "warn"`.
- **Remote timeouts and bounded retries:** `.cursor/rules/remote-timeouts-retries.mdc` (`alwaysApply`, org rule — template sync [repository-helpers#570](https://github.com/the-hcma/repository-helpers/issues/570)). Every `TcpStream` must set connect/read/write timeouts (reusing `request_timeout_ms`) and bound name resolution; every retry is capped **or** `Instant`-deadline-bounded, reconnects per attempt with the remaining budget, backs off with jitter, retries transient failures only, and re-sends only idempotent requests — never a device command. See the rule for the exact policy.

---

## Development

```bash
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test --workspace
git diff --check
```

Useful local commands:

```bash
make install
rusty-jack list
rusty-jack status
rusty-jack picker
rusty-jack upgrade
```

Hardware-mutating tests are ignored by default. Do not enable them unless you intend to change the Mac's current audio route.

Shell helpers live in `scripts/` **without** a `.sh` extension (for example `scripts/do-release` or `scripts/publish-release`, not `scripts/publish-release.sh`). Match existing script style: `#!/usr/bin/env bash`, `set -euo pipefail`, and executable bit set. Maintainer release flow: [docs/RELEASING.md](./docs/RELEASING.md) (`make do-release`).

---

## Commits, Stacking & Pull Requests

> Stacking backend is **`gh-stack`** (see `.github/stacking-tool` and `.cursor/rules/stacking-tool.mdc`). Org skill: [repository-helpers `.cursor/skills/gh-stack/SKILL.md`](https://github.com/the-hcma/repository-helpers/blob/main/.cursor/skills/gh-stack/SKILL.md). Do **not** use Graphite (`gt`) on this repo.

- **Worktree-per-stack.** Every new stack is created via `start-development --worktree <name> --no-interactive`.
- Never work directly on `main`. Create layers with `gh stack init <branch>` / `gh stack add <branch>`, then `git add` / `git commit` as usual.
- Keep each branch focused on one logical change.
- Before publishing/submitting any PR, run the required local gates (see **Pre-Commit Checklist** below). Prefer repository-helpers **`scripts/dev/submit-stack`** (runs pre-pr checks, then `gh stack submit --auto --open`). Agents must always pass `--auto` (and prefer `--open`) — never interactive `gh stack submit` / `gh stack view` without `--json`.
- Merge only after the user explicitly confirms, and only with `${REPOSITORY_HELPERS_DIR:-$HOME/work/ai/repository-helpers}/scripts/dev/merge-stack --pr <n>` from the PR's worktree: it picks the right command for the repository's merge setup (`gh stack merge` for a stacked PR, the merge queue or auto-merge otherwise) and confirms the enqueue. For a PR in a gh stack, pass the top PR's number and run it from that stack's worktree: it refuses a lower layer, and it lands the top PR and every open PR below it, so name those PRs and get confirmation for the whole stack first. Do not call `gh pr merge` or `gh stack merge` by hand, do not add the `merge-it` label, and do not pipe the command through `tail` or `head`: read its exit status and output. Release Please release PRs are the one exception: the operator lands them with `make do-release` from the primary worktree (see `docs/RELEASING.md`), which asks for confirmation before it merges, so do not merge a release PR by hand either.
- Follow **Conventional Commits** for branch commits when practical: `feat:`, `fix:`, `chore:`, `docs:`, `test:`, `refactor:`.
- PR descriptions must include **Summary** and **Test plan** at minimum.

### Stacked PRs: fix bottom-up before publish

Each PR in a gh-stack is CI-tested against its merge base. A fmt, clippy, or test failure in an early branch fails the entire stack on GitHub Actions.

Before publishing a stack:

1. Check out the **bottom** branch (closest to `main`).
2. Run the **Pre-Commit Checklist** gates.
3. Fix failures, commit on that layer, then restack upstack per `.cursor/rules/stacking-tool.mdc` as needed.
4. Repeat on each subsequent branch until the stack tip passes all gates.
5. Only then submit via repository-helpers `scripts/dev/submit-stack` (or `gh stack submit --auto --open --remote origin`).

---

## Repository Practices

Run from [repository-helpers](https://github.com/the-hcma/repository-helpers):

```bash
scripts/check-repo-practices --repo the-hcma/rusty-jack --suggest
```

---

## CI Checks (all must pass)

CI lives in `.github/workflows/ci.yml`:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo build --release --target aarch64-apple-darwin
cargo build --release --target x86_64-apple-darwin
```

No PR may be merged with a failing CI check.

---

## Pre-Commit Checklist

- [ ] `cargo fmt --all`
- [ ] `cargo clippy --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] `git diff --check`
- [ ] No secrets, local config, logs, or private hostnames in the diff
- [ ] User-facing behavior is documented in `README.md` or `docs/USAGE.md`

## Review workflow

Ship a PR with the repository-helpers tools, never with hand-rolled `gh` calls (`rh="${REPOSITORY_HELPERS_DIR:-$HOME/work/ai/repository-helpers}"`):

1. Before each push batch run `"${rh}/scripts/dev/pre-pr-checks"` from your stack worktree and require exit 0. Submit with `"${rh}/scripts/dev/submit-stack"`.
2. After CI is green run `"${rh}/scripts/wait-for-agent-review" loop --pr <n>`. On exit 3 it prints the exact `reply-thread` / `reply-comment` and `resolve-thread` / `resolve-comment` command for each pending item: fix all of them, run `pre-pr-checks` and push once for the whole round (every push starts a CodeRabbit review and its hourly allowance is small), then reply to each item with that command and resolve it. Never resolve without replying, and reply with those commands, not `gh pr comment` or `gh api graphql`: a top-level PR comment is only linked to its feedback by the `(In reply to <url>)` text `reply-comment` writes, so a hand-rolled reply leaves the loop exiting 3 on the same item. Exit 3 ends the loop, and replying and resolving does not restart it: after you push the fixes, run `loop --pr <n>` again and repeat until it ends with exit 0 on the current head. A round-cap or silent-reviewer completion note only gives the reason it stopped waiting: it never replaces exit 0, so a non-zero exit with such a note is a failure to report, not a completion.
3. Once the loop has completed on the current head, merge only with `"${rh}/scripts/dev/merge-stack" --pr <n>`, and only after the user says to merge. Never run `gh pr merge` or `gh stack merge` by hand: `merge-stack` refuses a PR with any unresolved review thread, answered or not.
4. The canonical playbook is `${rh}/.agents/skills/ship-and-review/SKILL.md`; when this block and the playbook disagree, follow the playbook.

## Git commit identity

Follow `.agents/rules/git-commit-identity.md`. Do not add a `Co-authored-by:` trailer or other agent attribution. Before committing, verify commit signing (`commit.gpgsign` / `user.signingkey`) and that `~/.cursor/cli-config.json` has `attributeCommitsToAgent` and `attributePRsToAgent` set to false.
