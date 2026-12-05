## Learned User Preferences

- Aim for Claude-parity Cursor integration (approve/reject/interrupt/focus/new session), not lifecycle-only Limited status.
- When shipping a Microbridge release, confirm version bumps and that DMG (and other release) assets were published—not only that the PR merged.
- Do not admin-bypass failing required CI on Microbridge merges; CodeRabbit rate-limit failures alone are non-blocking.

## Learned Workspace Facts

- This is the `DevVig/microbridge` repository. The Tauri UI lives in `apps/microbridge-ui` and the daemon lives in `crates/microbridged`.
- Integrations split into community adapters (Cursor, Factory, T3 Code, OpenCode) and host-attributed/native hosts (Claude Code, Codex, Synara, CNVS); host-attributed names appear on sessions and may not get separate Integrations tiles.
- Claude reaches full control via FSEvents on `~/.claude/projects` journals; Cursor historically used hooks-only `ingest_lifecycle` (Limited)—ACP is the intended path toward Claude-parity.
- Community adapter “Setup needed” / “Waiting” usually means hooks or the host app are not yet delivering lifecycle events, not only a UI selection bug.
- Release pipeline is tag-driven: GitHub Release (DMGs/tarballs) → Homebrew formula bump PR → `finalize-release` smoke/promote; Intel finalize must use `brew services list --json` (not pipe-to-awk/grep) to avoid Broken pipe flakes.

## Before opening a pull request

1. **Search first.** Before creating a branch or PR for a named task, list open PRs in this repo (`gh pr list --state open` or GitHub search) and look for an existing PR whose title, branch, or description matches the same task (including drafts). Match on task intent, not only exact title — e.g. "independent PR review fallback", "Codex review fallback", same Linear/issue id.
2. **At most one open PR per task.** If an open PR already covers the task, do **not** open another. Update that PR's branch in place, or stop and report the existing PR URL. Keep the existing PR's head branch when a rename would otherwise require a replacement PR.
3. **Fallback / review-policy PRs.** At most one open fallback, review-policy, or review-evidence setup PR per repo for the same design. If a newer approved design already merged (or is open) for that purpose, do not open a parallel draft of an older design — stop and report the superseding PR.
4. **Multi-repo rollouts.** When copying the same change across repos, check each target repo independently before opening. A shared payload hash or identical title across org repos is not permission to open a second PR in a repo that already has one.

If unsure whether two PRs are the same task, prefer updating the earlier open PR and ask the owner before opening another.

## Cursor Cloud development

- Install `libudev-dev` and `libhidapi-dev` on Linux before running the Rust build. The default build includes HID support.
- Start the daemon with `cargo run -p microbridged`. In a separate terminal, inspect it with `cargo run -p microbridgectl -- status`.
- Run `npm run dev` in `apps/microbridge-ui` for browser-only development. It displays a demo snapshot. The native Tauri app and its live daemon connection require the desktop prerequisites documented in [INSTALL.md](INSTALL.md).
- For a software smoke test, run `node adapters/reference-echo/index.mjs` once so the daemon discovers the adapter. Enable `reference-echo` using the local UI socket described in [docs/protocol.md](docs/protocol.md), then rerun the adapter and use the CLI to verify its lifecycle transitions. The smoke test works with hardware control disabled.
- The [Makefile](Makefile) documents the standard local checks. The [governance guide](docs/governance.md#branch-protection-main) lists the required GitHub check names.
