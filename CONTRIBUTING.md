# Contributing to Neonwake

Thank you for helping. Neonwake has one goal: to make **the target title** playable
on Windows x86-64 PCs. Every change should move it closer to a
[playability gate](docs/PLAYABILITY.md), or fix something that blocks one.

The rules below apply to code, docs, tests, commits, issues, pull requests, logs and
screenshots. They also apply to work done with AI tools.

## 1. Privacy and legal rules

These rules always apply, and a pull request that breaks one won't be merged.

- **Never name a real game.** Say "the target title". Don't name other commercial
  games either, including in test data, file names, comments or commit messages. Don't
  include anything that identifies a game, such as title IDs, serial numbers, build
  numbers, paths or images.
- **Never add game files or console files.** That includes game files or dumps,
  decrypted modules, captured shaders or command buffers, saves, firmware, keys,
  certificates or SDK files. It also includes anything leaked or confidential. Use
  synthetic data that you wrote yourself.
- **Never copy proprietary code,** whether from Sony, a game, an SDK or anywhere else,
  even if you change or translate it.
- **Keep private things private.** Use the ignored `local/`, `captures/` and
  `reports/private/` folders for private files. Don't share local paths, user names,
  email addresses, device IDs (such as GPU UUIDs), crash dumps or unredacted logs.
- **Only share what you're allowed to.** If you're not sure whether you can use
  something, ask in an issue first, without attaching it.

## 2. Licences and credit

Neonwake is [GPL-2.0-only](LICENSE). Code that is added must be compatible with it.

- **You must be allowed to contribute your code.** By contributing, you agree to
  license it under GPL-2.0-only.
- **Check the licence before reusing code.** GPL-2.0-only, GPL-2.0-or-later and
  permissive licences such as MIT are generally fine. Apache-2.0 alone is not
  compatible. Code with no licence can't be used.
- **Keep existing notices.** Copied or adapted files keep their copyright and licence
  lines. Add a dated line saying they were modified for Neonwake.
- **Credit the projects you use.** Add a line to the
  [README's credits](README.md#license-and-credits), and put any required licence text
  in [`LICENSES`](LICENSES).
- **Rewording isn't rewriting.** Code based on someone else's is still theirs, even if
  you rename, reorder, translate or reformat it. You can only drop the credit if you
  write new code from public documentation, without the old code.
- **Dependencies:** pin exact versions in `Cargo.lock`, and update
  [the dependency list](docs/DEPENDENCIES.md) in the same pull request.

## 3. Code rules

### Big O and performance

**Every pull request that adds or changes an algorithm needs a Big O review.** This
matters most for anything that handles guest data, such as shaders, command buffers,
memory or files.

- **Use the best practical algorithm.** A slower one is only acceptable if an
  enforced limit keeps it cheap. Name the limit, and check it **before** the expensive
  work.
- **In the pull request, state the time and memory cost** of each new or changed
  operation, such as "O(n log n) time and O(n) memory for n blocks".
- **Watch for hidden costs:** searches inside loops, repeated copies, work that's
  repeated instead of reused, and graph walks that can visit the same thing many times.
- **Don't let input control the recursion depth.** Use a loop with an explicit stack,
  or enforce a depth limit that is tested on a small stack.
- **Back it up.** For slow paths and guest input, measure at least three increasing
  sizes and include the results. Prefer counts, such as allocations, to timings.
  Growth tests must not fail at random on slow machines.
- **Get an independent review.** Someone other than the author must check the costs.
  This can be another contributor, or an AI review in a separate session that didn't
  write the code.

### Reuse, simplicity and refactoring

- **Reuse existing code** instead of copying it. If two places need the same logic,
  share it.
- **Don't overengineer.** Build what the current work needs, as simply as possible.
- **Prove that a refactor still works.** Compare its results with the old version, or
  with an independent check, on many inputs, including edge cases. Then break the new
  code on purpose, one change at a time, and check that a test fails each time.

### Correctness

- **Never report success that didn't happen.** Unsupported behaviour must fail
  clearly. Skipped draws, placeholder memory, disabled required features and missing
  writes don't count as working.
- **Guest input is untrusted.** It must not cause a panic, a stack overflow, a hang or
  unlimited memory use.
- **Results must be deterministic.** Don't use environment variables or anything else
  that can quietly change them.
- **Unsafe code** needs a `// SAFETY:` comment proving it's sound at that point. Unsafe
  functions need a `# Safety` section. Keep unsafe code in as few places as possible.
  Crates that don't need it should forbid it.
- **Write workarounds down,** with the condition for removing each one.

## 4. Tests and checks

Run the same checks as CI before you open a pull request:

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo test --workspace --release --locked
cargo run --locked -p neonwake -- replay fixtures/synthetic/compute-alias.nwfix
cargo run --locked -p neonwake -- --status
```

- **Add tests with each change.** Each fix needs a test that fails without it.
- **Don't add flaky tests.** Repeat tests that use threads or timing many times before
  you submit them.
- **CI doesn't run GPU tests.** Run the ignored GPU tests yourself when you change GPU
  code, and say which GPU and driver you used. See the
  [development guide](docs/NEONWAKE_DEVELOPMENT.md).
- **Report results separately** for CPU tests, SPIR-V validation, GPU tests and guest
  runs. One doesn't prove another.

## 5. Pull requests

- **Keep each pull request focused** on one change, and link its issue.
- **Describe what changed and why.** Include the commands you ran with their results,
  the Big O analysis, what you didn't test and the known limits.
- **Base it on `main`.** If `main` changes, merge it into your branch instead of
  rebasing shared history.
- **Never force-push** a branch that someone else may use, and never rewrite pushed
  history.
- **Every pull request needs a review** by someone other than its author before it's
  merged. Fix review findings in new commits, so that reviewers can see what changed.
- **Merge with "Create a merge commit"**, so that every commit keeps its author.
  Squashing or rebasing is only allowed if the authors agree.
- **Close an issue only when all of its requirements are met.**

## 6. AI-assisted contributions

AI tools are welcome, and every rule here still applies.

- **You're responsible for the result.** Understand, test and review it before you
  submit it.
- **Keep private data out of AI tools,** as well as out of the repository.
- **Have it reviewed independently,** by a person or an AI session that didn't write
  it. Give the reviewer the code and requirements, not your conclusions.
- **Say that AI was used,** for example with a `Co-Authored-By` line in the commit.

## 7. Reporting results

Use the [target-title result template](.github/ISSUE_TEMPLATE/target-title-result.yaml).
Include the exact commit, your hardware and driver, the steps, and pass, fail or
untested for each gate. Remove anything that identifies the game or your machine.

These rules don't replace the [licence](LICENSE) or legal advice. If something isn't
covered, ask in an issue.
