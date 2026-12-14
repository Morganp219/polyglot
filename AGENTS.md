# AGENTS.md

Guidance for anyone (people or AI agents) working on Polyglot.

## How work is organized

- **One feature, one thread, one branch.** Every new feature or larger fix is developed in its own thread on its own branch, named `feature/<short-name>` or `fix/<short-name>`.
- **Merge through pull requests.** Never push feature work straight to `main`. Open a pull request, keep it focused on that one feature, and merge it once it builds and the tests pass.
- Start each branch from the latest `main`, and rebase it onto `main` before merging if `main` has moved.
- Small documentation-only changes (like this file) may go to `main` directly.

## Stack

- **Rust** (edition 2021), native desktop app, no web view.
- **egui / eframe 0.38** (glow backend) for the whole UI.
- **syntect + two-face** for syntax highlighting with Sublime/TextMate grammars (194 languages built in, more from `~/.config/polyglot/syntaxes`).
- **tree-sitter** (grammar crates per language) for code folding and expand/shrink selection.
- **ignore + regex** for the file index and find in files; **rfd** for native file dialogs.
- Git features shell out to the `git` command line so the user's config, SSH keys and credential helpers work unchanged.
- Fonts: Inter (interface) and JetBrains Mono (code), bundled in `assets/fonts` under the OFL.

## Layout

- `src/main.rs` — command line (`polyglot .`, `polyglot file.py`) and window setup
- `src/app.rs` — the UI: top bar, side panels, tabs, editor, palette, modals
- `src/highlight.rs` — language detection, incremental and lazy highlighting (only up to the lines on screen; big files finish on a background thread), and the fallback coloring for sparse grammars
- `assets/syntaxes/` — bundled grammars that override bat's (baked in by `build.rs`)
- `src/syntax_tree.rs` — Tree-sitter structure (folding ranges on a background thread, expand/shrink selection); highlighting stays on syntect. Parsers are created on first use and trees are not kept, to keep memory low
- `src/workspace.rs` — folder tree, file index, background search
- `src/edit_ops.rs` — pure text operations, unit tested
- `src/multi_cursor.rs` — multiple cursors (pure, unit tested). The TextEdit keeps the primary cursor; extra cursors live in egui memory per view, and while there are any, `app.rs` takes typing/movement/clipboard keys away from the TextEdit and applies them to every cursor
- `src/icons.rs` — vector icons drawn with the painter
- `src/claude_cli.rs` — runs the user's `claude` (Claude Code) headless and parses its stream-json events
- `src/forge.rs` + `src/forge_ui.rs` — "Build a feature": describe a feature, Claude Code writes it into Polyglot's own source on a `feature/<slug>` branch, Polyglot rebuilds, commits and restarts into the new build; undo is `git revert` + rebuild. History lives in `.git/polyglot-features.json` of the source checkout
- `src/claude.rs` — Claude Code side panel: runs the user's `claude` CLI in stream-json mode, permission cards, `find_claude()`
- `src/split.rs` — editor groups (split panes): a tree of rows/columns; tabs point at `App::docs` indices, each group has its own view id per document
- `src/code_view.rs` — the code editor widget (replaces egui's `TextEdit` for files): a line index patched on each edit, undo as small diffs shared by every pane, a row map for folds and word wrap, and layout/painting of only the rows on screen. The selection still lives in egui's `TextEditState` under each pane's view id. Edit a document's text through `Doc::set_text` (or the widget), never by assigning `d.text`, so the index and undo stay in step
- `src/minimap.rs` — minimap beside the editor (draws only visible lines; line tops come from the editor's row map)
- `src/outline.rs` + `src/outline_ui.rs` — document symbols (from the same background Tree-sitter parse as folding, Markdown headings, or the language server's `documentSymbol` for other languages), the breadcrumbs bar above each pane, the Outline sidebar view and Go to Symbol (Cmd+Shift+O, or `@` in quick open)
- `src/remote.rs` + `src/remote_ui.rs` — remote folders over SSH: paths look like `ssh://host/abs/path`; `remote::fs` picks local or remote by path (use it instead of `std::fs` for anything that may be in the workspace). Runs the user's `ssh` with one shared connection per host; git and the terminal run on the server; LSP and Claude Code stay local-only. `cargo test --release -- --ignored remote` tests against `ssh localhost`
- `src/lsp.rs` — language server client (servers start lazily per language and project root; `cargo test --release -- --ignored` runs it against installed servers)
- `src/debugger.rs` — Debug Adapter Protocol client (debugpy, lldb-dap / CodeLLDB / GDB, Delve), launch.json, "Debug current file"; `src/debug_ui.rs` — Debug view, console, toolbar pill. `cargo test --release -- --ignored debug_` runs real sessions against installed adapters
- `src/devices.rs` — iOS / Android simulators panel: lists and boots simulators (`xcrun simctl`) and emulators (Android SDK `emulator` + `adb`), polls the device screen into a texture, forwards taps/swipes/typing on Android via `adb shell input`, and builds + runs the open project (Xcode, Gradle, Flutter, React Native, Expo, Capacitor) as a `/bin/sh` script in its own process group. Test without Xcode or an SDK by putting fake `xcrun`/`adb`/`emulator` scripts on PATH / `ANDROID_HOME`
- `src/extensions.rs` — extensions: folders with an `extension.json` in `~/.config/polyglot/extensions` that add languages, grammars, themes, snippets, language servers and commands (declarative, no code loaded). Panel in the sidebar; format in `docs/extensions.md`, examples in `examples/extensions`
<<<<<<< HEAD
- `src/vim.rs` — Vim mode: a pure, unit-tested state machine (modes, operators, motions, text objects, `.` repeat, `/` search, `:` commands). The editor feeds it keys before the TextEdit; insert-mode typing still goes through the TextEdit
- `src/keymap.rs` — shortcuts as portable text (`Cmd+Shift+P`) for user keybindings; `App::keymap` holds the shortcuts in effect, so look shortcuts up with `App::shortcut(cmd)` rather than reading `COMMANDS` directly
- `src/settings_ui.rs` — the Settings screen (Cmd+,): searchable settings table (`defs()`; add new settings there) and the Keyboard Shortcuts editor
=======
- `src/live_server.rs` — Live Server: serves the open folder on 127.0.0.1:5500+, injects a reload script into HTML (Server-Sent Events; CSS swaps in place), runs `.php` through the user's `php -S` on a private port and proxies to it
>>>>>>> origin/main
- `examples/polyglot-demo` — a small folder with one file per language for trying things out

## Build, test, run

```sh
cargo build --release
cargo test --release
cargo run --release -- examples/polyglot-demo
```

On Linux you need `libxkbcommon-x11-0` and OpenGL. Headless screenshots work under `Xvfb` with `LIBGL_ALWAYS_SOFTWARE=1`.

## Style

- Keep the look of its own: accent color follows the active file's language, floating rounded cards, pill tabs, status chips. Don't reintroduce a VS Code style menu bar or activity bar.
- Draw icons with `icons.rs` rather than relying on emoji or icon fonts.
- Long-running work (search, git, indexing) runs on a background thread and reports back over a channel; never block the UI thread.
