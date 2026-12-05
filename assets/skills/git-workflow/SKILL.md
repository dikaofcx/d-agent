---
name: git-workflow
description: Safe git workflow: inspect, branch, commit, verify
version: 1.0.0
metadata:
  d-agent:
    category: engineering
    tags: [git, version-control, commits]
---

# Git Workflow

## When to Use
Use before committing, branching, rebasing, resolving conflicts, or opening a pull request. Also use when the user asks what changed or wants a clean history.

## Procedure
1. **Inspect before writing.** Run `git status --short`, `git branch --show-current`, and `git diff --stat`. Read `git diff` for files you are about to stage. Never assume the tree is clean.
2. **Preserve user work.** Do not discard untracked or modified files. If unrelated changes exist, leave them unstaged and say so.
3. **Branch from the right base.** Confirm the intended base branch. Use a descriptive branch name (`fix/expired-session`, not `patch-1`).
4. **Stage deliberately.** Add specific paths, not `git add -A`, when the tree contains unrelated work. Re-check `git diff --cached`.
5. **Write a message that explains why.** Subject in imperative mood, under ~72 chars; body for context, tradeoffs, and verification. Do not claim tests ran unless they did.
6. **Commit, then verify.** Run `git status`, `git log -1 --stat`, and the project's relevant checks. If a hook fails, fix the cause; do not bypass it unless the user explicitly asks.
7. **Push and PR only when asked.** Force-push only to your own branch and only after confirming the remote state.

## Pitfalls
- `git reset --hard`, `git clean -fd`, and force-push can destroy uncommitted user work. Never run them without explicit confirmation.
- Amending a commit that was already pushed rewrites shared history.
- A merge conflict resolution must preserve both intents; deleting "the other side" is usually wrong.
- Commit messages that say "fix stuff" make future bisects useless.
- Secrets in `.env`, keys, or tokens must never be staged; check the diff before committing.

## Verification
- `git status --short` shows only intended changes after the commit.
- `git show --stat HEAD` contains the expected files.
- The project's lint/test command passes, or the final report says exactly what could not be run.
