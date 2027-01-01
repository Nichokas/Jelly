# Working on Jelly

These rules are for everyone who changes Jelly, people and coding agents alike. Each one says why, so you can judge the cases it doesn't name. If a rule here fights the task in front of you, say so and get a maintainer's sign-off instead of working around it.

## What makes Jelly special

1. **Low memory.** Jelly must run well on ~1 GB RAM servers, because that is the hardware our users actually have. A memory regression is a bug. No unbounded caches; stream data instead of buffering it.
2. **Kind to spinning disks.** Many users keep their library on HDDs, where a random read costs milliseconds. Prefer sequential reads, batch writes and never write on every request. Don't wake idle disks without a reason.
3. **Behaves like Jellyfin, isn't Jellyfin.** Existing Jellyfin clients must work unmodified, so follow the Jellyfin API and, when unsure about behavior, match what Jellyfin does. But never copy Jellyfin's code. It was designed for bigger machines and a different runtime, so in many cases its solution is not the right one for Jelly. It is also GPL, and copying it would break Jelly's MIT license.
   Don't read its server source, decompile or reflect over its assemblies, or read a GPL port of it either: code written after reading theirs is hard to defend as our own. Learn what Jellyfin does from its published OpenAPI documents, its public documentation, the source of its clients, and the answers of a running official server, and pin what you learn with a test.
4. **Simple.** Implement what is needed now. Every option, layer or dependency added "just in case" costs memory, review time and maintenance.
5. **Private by default.** People self-host to keep control of their data. Nothing leaves the server unless the user explicitly runs it. The one exception is the update check that `jellyup install` turns on: every night it asks GitHub for a new release, sends nothing about the server or its library, and stops with `jellyup auto off`.

## Plugins

Jelly cannot run Jellyfin's plugins, which are .NET assemblies. It has two kinds of its own, and clients see both through Jellyfin's normal plugin routes and dashboard pages.

- **Built in:** Jelly's own version of a popular Jellyfin plugin, written in Rust in this repository, such as the metadata providers in `src/plugins/metadata.rs`. Use this only when the work needs Jelly's internals.
- **Portable:** one WebAssembly module that Jelly interprets with `wasmi`, chosen because it needs little memory. A module sees no files or paths and reaches only the servers it declares. Prefer this for anything that talks to an outside service.

Portable plugins live in `plugins/`, one folder each:

- `plugins/intro-skipper` is bundled in Jelly's binary.
- The others, such as `plugins/open-subtitles`, are published. `plugins/manifest.json` and `plugins/modules/` are the official repository, which every server lists by default and reads from `main` on GitHub.

After a change, run `cargo e2e plugin-wasm` and commit what it writes. For a new plugin, copy `plugins/open-subtitles` and add its folder to `PUBLISHED` in `tests/src/tools/plugin_wasm.rs`, to `renovate.json` and to `.github/workflows/security.yml`.

- **Version 1 of the interface is a promise.** `src/plugins/runtime.rs` and `src/plugins/subtitles.rs` describe it. Installed modules depend on it, so add to it without changing what exists. An incompatible change needs a new version.
- **A published module never changes.** Servers compare its SHA-256 with the manifest, so every change needs a new version in `plugin.json` and a line such as `- 1.0.1.0: What changed.` in `CHANGELOG.md`. That is also why these plugins have their own lockfiles: an update of Jelly's dependencies must not change them.
- **Merging to `main` publishes.** Released servers see the new manifest at once, before they get a new Jelly. A plugin that needs a change in Jelly has to wait for the release that has it.
- **Don't widen the sandbox for one plugin.** Its limits on memory, time, requests and hosts protect small servers and people's data. `THREAT-MODEL.md` lists them in I54 to I57.
- **Tests never contact GitHub or a real provider.** The harness points `JFRS_PLUGIN_GATEWAY` at a closed port. A suite that needs answers points it at a fake server, as `tests/src/suites/provider_plugins.rs` does.

[docs/guide.md](docs/guide.md#install-plugins) explains plugins to users. It also covers dashboard extensions, which are JSON descriptors in the media folder that only add a page.

## Security issues

If you find a vulnerability or anything that could disrupt active instances of Jelly by a third party, do not open a public issue, PR, discussion or commit message about it. Report it through GitHub's private vulnerability reporting (Security > Report a vulnerability). A fix for a reported vulnerability must go in a private fork of the advisory, never in a public branch.

GitHub runs no CI and no review bots in those private forks.

## Pull requests

- **Open a PR only when your human asks for one.** A PR asks a maintainer for their time, so it should come from a person who wants it.
- **At most three open PRs per person.** Review time is the scarce resource. A fourth PR is closed automatically; open it again once one of the others is merged or closed. The owner and maintainers are exempt.
- **One problem per PR.** Cleanups and refactors go in their own PR, so each change can be reviewed and reverted on its own.
- **Keep it small.** Each PR gets a size label from its changed lines, lockfiles aside: `size/S` under 50, `size/M` under 200, `size/L` under 500, `size/XL` under 1000 and `size/XL+` from 1000. Small PRs get reviewed first; split an `XL+` PR if you can.
- **Show that it works.** Say how you found the problem, how you checked the fix and what you saw. "Tests pass" is not evidence on its own. A performance PR needs before and after numbers: RSS, timings or disk reads.
- **Keep it mergeable.** A PR with conflicts gets the `needs-rebase` label and is closed after seven days without activity, so stale branches don't pile up. Merge or rebase onto `main` to keep it open.
- **Answer the review bots.** When bots review a PR, check each finding against the code. Fix the real ones, and dismiss a false one with a written reason in its thread, so the next reviewer sees why it was left.
- **Say who did the work.** End the PR description with the model and harness that wrote the change, such as the model name and "in Claude Code" or "in Codex", or "none" if you wrote it yourself. Reviewers read agent-written code differently, and the template has a section for it.
- **Commits:** a conventional, plain-language subject such as `fix(scan): skip unreadable folders`, and no body. The why goes in the PR description.

## Checks

CI runs the full suite on every PR, so run the focused checks for what you changed instead of everything:

- `cargo fmt-src --check`, `cargo fmt-tests --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings` and `cargo test --locked --workspace`
- `cargo build --release --locked`, then `cargo e2e suites <suite>` for the HTTP suites you touched (`--list` prints their names)
- `cargo e2e jellyup` when you change `scripts/jellyup`; run it as a normal user, not root

[docs/testing.md](docs/testing.md) explains every suite, the contract audit and the comparisons with Jellyfin.

## Working habits

- **Leave style to the tools.** Run `cargo fmt-src` and `cargo fmt-tests`, which also order imports, and fix what Clippy reports. Where they accept two styles, follow the file you are in, and don't restyle lines your change doesn't need. Every such line is one more to review and to conflict with other PRs.
- **Stop only the processes you started**, by their PID. Other processes may be someone's running server.
- **Don't leave long-running processes detached.** A forgotten server holds ports that the suites need.
- **Don't commit plans, research notes or scratch files.** The repository holds code, tests and the docs users need.
- **Comments explain why, never what.** Write docs only for constraints that the code can't show.
