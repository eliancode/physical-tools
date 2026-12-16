# Agent instructions

- **Installing, not developing?** Follow [llms-install.md](llms-install.md). The rules below are for changing the code.
- **No secrets in git:** the printer's access code lives in `~/.config/physical-tools/`, never here.

## Working on the repo

- **Own branch, own worktree:** start from the latest `origin/main` in a separate worktree. Never work in the main
  checkout, so other agents can work undisturbed.
- **Open a pull request:** follow the [contribution workflow](CONTRIBUTING.md#workflow) and target `main`. In T3 Code,
  link the PR to the current thread.
- **Review first:** ask the user to review the PR. Merge only with the user's explicit permission, given in the
  original request or later. Never push directly to `main`.
