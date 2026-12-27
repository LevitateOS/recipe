# Working on Recipe

These rules cover the whole repository. Inside a LevitateOS checkout, the `AGENTS.md` of that repository applies too.

- Read `CLAUDE.md` first: the design rules, the source map, and which document answers which question.
- Fix a fault in the code that owns the behavior, with the smallest direct change, and keep edits that are not yours.
- No unit tests, also not as doctests, under another name or against mocks. Remove one you find.
- Check a change with `cargo check` and `cargo clippy`, and with the end-to-end case it touches when that helps (`tests/e2e.rs`; its header says what it needs). There is no required set of checks for a commit.
- Keep the runtime checks that prevent invalid results or destructive actions. Never hide a failure or report a success that did not happen; say what was not checked.
- When behavior changes, change the documents and `CHANGELOG.md` with it.
- Work goes straight to `master`, without branches. Commit and push each finished change and leave no uncommitted edits.
