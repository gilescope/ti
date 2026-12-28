# ti

`ti` is a focused terminal Git review tool: a flat change list on the left and a
syntax-aware diff on the right.

Run it from a repository, or give it one explicitly:

```sh
cargo run --release
cargo run --release -- /path/to/repository
```

It shows `STAGED`, `UNSTAGED`, and `UNTRACKED` files. If there are no tracked
worktree changes, it instead shows the files changed by `HEAD` under `LAST
COMMIT`. Each file carries Git's own status letter, as in `tig status`: `A`
added, `M` modified, `D` deleted, `R` renamed, `?` untracked.

Replaced blocks of two or more lines are shown side by side, old on the left
and new on the right, when every line fits in half the pane. Context, pure
additions or deletions and one-line swaps stay full width, stacked, so the
split only appears where two versions compete.
A one-line change that only adds or only removes a bit is shown once, as
context, with just that bit marked: green when added, red and struck through
when removed.

## Keys

- `q` — quit
- `j`/`k` or Up/Down — move through the file list
- Enter — expand/collapse the selected status group
- Right — move focus from the tree to the diff
- Left — return from the diff to the file list (or collapse a selected group)
- Up/Down — scroll the focused diff or full-file view
- `v` — toggle between patch and the full selected file
- `w` — wrap/unwrap long diff and file lines
- `s` — cycle the diff layout: split auto, unified, split
- `+` / `-` — increase/decrease patch context while keeping the current diff line anchored
- `j`/`k` or `[`/`]` — move between diff hunks
- `r` — refresh Git state
- `C` — `git commit` (your editor and hooks run as usual), then refresh
- `P` — `git push`, showing its output until Enter
- `[` / `]` — select the previous/next diff hunk
- `a` — stage the selected unstaged hunk
- `u` — in the file list, stage/unstage the whole selected file (or a whole group); in the diff, toggle the selected hunk

Mouse wheel scrolls the pane under the pointer: over the file list it moves
the highlight, and a click selects a file. The file pane is only as wide as its
longest path needs; drag the divider to make it narrower still. Drag
within the right pane to copy selected text through OSC 52 (supported by most
modern terminal emulators).

On a branch, the file list continues past the worktree with one row per
commit since the default branch (`origin/HEAD`, else `main` or `master`),
newest first. Unpushed commits wear a green `+`; each row ends with the
commit's added and removed line counts and a bar scaled to the branch's
biggest commit, so a comment-only commit is easy to tell from the real change.
Selecting a commit shows its message as Markdown; Enter unfolds it into its
files, each showing that commit's diff. `-` and `+` jump to the next older or
newer commit row; staging keys leave committed items alone.

Off a branch, `-` selects an older commit and `+` returns toward `HEAD`; the
footer shows its abbreviated SHA and subject.

Rust, TOML, JavaScript, TypeScript, TSX, Lean, Markdown, and JSON diffs are highlighted with
Tree-sitter. Text patches are evaluated with Myers and patience algorithms
inside a shared one-second budget; the shorter patch wins. Binary, oversized,
or budget-exhausted input falls back to Git's own patch.

## Benchmarks

```sh
cargo bench --bench render
cargo bench --bench render -- --save-baseline before   # then change something
cargo bench --bench render -- --baseline before
```

Inputs are synthetic and deterministic. `highlighted_diff/rs` is a ladder over
line counts: read its intercept as the per-call cost and its slope as the
per-line cost. `open/fixture` is warm-cache startup (git subprocesses included);
measure a cold start by hand with `GIT_TRACE_PERFORMANCE=<file> ti`.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this crate by you, as defined in the Apache-2.0 license, shall
be dual licensed as above, without any additional terms or conditions.
