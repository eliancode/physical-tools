# Contributing

Thanks for helping!

AI-assisted contributions are very welcome. They're the norm here.

## Ground rules

- **Safety changes need extra care.** Anything that touches the approval path, capabilities, the G-code checks or file
  access ([docs/safety.md](docs/safety.md)) must keep "an agent cannot start a print without a person" true, and needs a
  test that proves it.
- **Do not claim what you did not verify.** If a driver call was only tested against a fake, say so in its docs, as the
  CC2 driver does.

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

If you can, try your change with an agent in a real project or a scratch project outside this repository.
Testing here can be misleading because the agent reads this repository's own rules.

## Adding a printer

Write a plugin ([protocol](server/docs/device-plugin-protocol.md), with a working example in
`server/crates/physical-device/examples/mock_printer_plugin.rs`) or a compiled driver implementing the device standard
in `physical-device`. Document honestly which calls you verified on hardware and which only against a fake.
