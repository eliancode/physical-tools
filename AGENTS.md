# Agent instructions

This repository is `physical-tools`: an MCP server (Rust, in `server/`) that lets agents design, slice and print on a
3D printer, plus its CAD worker. Start with [README.md](README.md), then [docs/architecture.md](docs/architecture.md)
and [docs/safety.md](docs/safety.md). [CONTRIBUTING.md](CONTRIBUTING.md) has the setup.

- **All work goes through a pull request** against `main`, from your own branch or worktree. Branch from the latest
  `origin/main` and rebase or merge it before opening the PR.
- **Commit cadence:** batch related work into a few meaningful commits; no atomic-commit workflow.
- **Do not implement behaviour nobody has specified.** If it is unclear how something should work, ask in an issue or
  to the person you work for before building it.
- **Safety first:** never weaken the approval path, the capability checks, the G-code checks or the file fences without
  an explicit request, and keep a test that proves an agent cannot start a print on its own.
- **Record decisions in the docs** (`docs/`), with the reason and an absolute date, in the same piece of work. Plans
  in `docs/roadmap.md` are direction, not commitment.
- **After changes under `server/`:** `cargo test --workspace`, and re-run `server/deploy/install.sh --enable` if you run
  the service locally (it never overwrites `server.toml`).
- **No secrets in git:** the printer's access code lives in `~/.config/physical-tools/`, never here.
