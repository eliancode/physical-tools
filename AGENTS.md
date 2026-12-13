# Agent instructions

- **No secrets in git:** the printer's access code lives in `~/.config/physical-tools/`, never here.

## Making videos

- **Check first.** Before pitching or making a video, read the [video idea log](docs/video-ideas.md). Check recent
  media branches, PRs and local exports for work not yet logged. Watch the available cuts or sample frames across
  them; titles alone miss repeats. Add missing ideas to the log.
- **Make a new idea.** Don't reuse a subject, hook or signature visual from an earlier idea, even a rejected one,
  unless the user explicitly asks to revisit it. A new color, name or use for the same shape doesn't count.
- **Log every idea as it comes up**, including user suggestions, alternatives and abandoned drafts. Record the date,
  subject, hook, visual treatment and status before production. Update the entry when it changes, including why
  it was dropped or where to find the finished cut. Keep the history.

## Working on the repo

- **Own branch, own worktree:** start from the latest `origin/main` in a separate worktree. Never work in the main
  checkout, so other agents can work undisturbed.
- **Open a pull request:** follow the [contribution workflow](CONTRIBUTING.md#workflow) and target `main`. In T3 Code,
  link the PR to the current thread.
- **Review first:** ask the user to review the PR. Merge only with the user's explicit permission, given in the
  original request or later. Never push directly to `main`.
