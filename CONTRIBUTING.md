# Contributing

Thanks for helping. This project moves real machines, so changes are reviewed with that in mind.

## Ground rules

- **Open an issue first for anything that is not obvious**: a new tool, a new permission, a new device. For behaviour
  nobody has specified, the answer to "how should it work?" comes from a person, not a guess. See
  [docs/roadmap.md](docs/roadmap.md) for what is already known to be missing.
- **Safety changes need extra care.** Anything that touches the approval path, capabilities, the G-code checks or file
  access ([docs/safety.md](docs/safety.md)) must keep "an agent cannot start a print without a person" true, and needs a
  test that proves it.
- **No secrets in git.** A printer's access code lives in `~/.config/physical-tools/`, never in the repository, a test
  fixture or a doc.
- **Do not claim what you did not verify.** If a driver call was only tested against a fake, say so in its docs, as the
  CC2 driver does.
- AI-assisted contributions are fine, and much of this code is agent-written. You are responsible for reading what you
  submit and for running it.

## Workflow

Work on a branch from the latest `main` and open a pull request against `main`. Keep related work in a few meaningful
commits. Rebase or merge the latest `main` before you open the PR.

## Development setup

```sh
cd server
cargo build --workspace
cargo test --workspace          # unit and integration tests, all against fakes
cargo clippy --workspace --all-targets
cargo fmt --all --check

cd workers/cad && ./setup.sh && .venv/bin/python -m pytest -q    # the CAD worker
```

`physical-server run --demo` starts the API with in-memory fakes and no hardware. For the real thing you need OrcaSlicer
(see [server/docs/install.md](server/docs/install.md)). After changing anything under `server/`, re-run
`server/deploy/install.sh --enable` so a locally installed service matches the code; it never overwrites `server.toml`.

## Trying it in a realistic project

The tools are meant to work in *anybody's* project, so test them in a scratch project that is not this repository, and
whose layout differs from the briefing's default (for example `parts/<part>/` with `NOTES.md` instead of
`cad/<part>/` with `README.md`). Point an agent at it and check that it:

1. follows the project's layout instead of the default;
2. calls `physical_briefing` before physical work, and **not** for a plain coding request;
3. refuses to size a part from a photograph and asks for a measurement;
4. stops at a filed print request until you ask it to print;
5. gets the approval prompt on `start_print`.

Running this inside the repository would be misleading: the agent would read this repository's own rules.

## Adding a printer

Write a plugin ([protocol](server/docs/device-plugin-protocol.md), with a working example in
`server/crates/physical-device/examples/mock_printer_plugin.rs`) or a compiled driver implementing the device standard
in `physical-device`. Document honestly which calls you verified on hardware and which only against a fake.
