# Agent instructions

- **No secrets in git:** the printer's access code lives in `~/.config/physical-tools/`, never here.

## Working on the repo

We push straight to `main`. There are no pull requests: agent-written code doesn't need that abstraction.

- **Own branch, own worktree:** never work in the main checkout, so other agents running at the same time aren't disturbed.
- **No PR:** don't open one.
- **Review first:** when the work is done, stop and ask the user to review the branch. You don't have permission to merge or push to `main` unless the user grants it, in the original prompt or later. Asking for review is how you ask for that permission, just not in a PR format.
