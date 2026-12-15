# Polyglot

A fast, native code editor written in Rust. No Electron, no web view: the whole UI is drawn with [egui](https://github.com/emilk/egui), and highlighting uses Sublime Text / TextMate grammars through [syntect](https://github.com/trishume/syntect) and bat's grammar collection ([two-face](https://github.com/CosmicHorrorDev/two-face)).

This project is a test of Claude Code's Project System.

![Polyglot editing Rust](docs/screenshots/1-rust.png)

## Its own look

Polyglot isn't a VS Code lookalike. The whole window takes on the color of the language you're editing, so Rust is copper, Python is blue and Go is cyan, and it eases between them as you switch tabs. The panels float as rounded cards on a darker desk. A single search pill replaces the menu bar, tabs are pills with a language dot, and the status bar is a row of chips inside the editor card. The interface uses Inter and the code uses JetBrains Mono, both bundled.

## Features

- **194 languages highlighted out of the box**, picked by file name, extension, or shebang line. Add any other language by dropping a `.sublime-syntax` file into `~/.config/polyglot/syntaxes` (Windows: `%APPDATA%\polyglot\syntaxes`).
- **29 color themes** with live preview (Catppuccin, Dracula, Nord, Gruvbox, Solarized, GitHub, Monokai, One Half and more). The whole window follows the theme.
- **Files panel** with folders, file badges, new file / folder, rename, delete, and drag-and-drop to open.
- **Git built in**: branch in the top bar, changed files colored in the file tree, added/changed/deleted line markers in the editor, and a Git panel to stage, unstage, discard, commit, pull and push (`Ctrl+Shift+G`). It runs your own `git`, so SSH keys and credentials just work.
- **Language servers (LSP)**: completions as you type (or `Ctrl+Space`), go to definition (`F12` or `Ctrl/Cmd`+click), hover info, error / warning squiggles with a problems chip in the status bar (`F8` jumps to the next one), **rename symbol** (`F2`, across every file the server knows about; other files open unsaved so you can review them) and **format document** (`Shift+Alt+F`, or automatically on `Ctrl/Cmd+S`; turn that off with "Format on Save: Turn On / Off"). If the formatter doesn't answer within two seconds the file is saved as it is. Polyglot finds servers you already have installed (rust-analyzer, pyright / basedpyright, typescript-language-server, gopls, clangd, sourcekit-lsp, jdtls, lua-language-server, zls and about 40 more) and starts each one only when you open a file of its language, stopping it again when the last such file closes. "Language Servers: Show Installed" lists what was found and what to install. Pick a different server or turn one off in `~/.config/polyglot/lsp.json`, e.g. `{ "python": { "command": "pylsp" }, "markdown": false }`.
- **Debugger**: breakpoints (click left of a line number or `F9`; right-click for conditional breakpoints and logpoints), start / continue (`F5`), step over / into / out (`F10` / `F11` / `Shift+F11`), pause, restart and stop from a toolbar that takes the search pill's place while debugging. The Debug view shows variables (expandable, double-click to change a value), watch expressions, the call stack (click a frame to see its variables and line) and exception filters; the debug console shows program output and evaluates expressions. It speaks the Debug Adapter Protocol, like VS Code, with the adapters you have installed: debugpy for Python, lldb-dap, CodeLLDB or GDB 14+ for Rust, C and C++, and Delve for Go. "Debug current file" works without setup (Cargo builds Rust crates, single C/C++ files are compiled with `-g`); `.vscode/launch.json` configurations are read as they are. `POLYGLOT_DAP_TRACE=1` prints the protocol traffic.
- **Remote folders over SSH** (*Remote: Connect to SSH Host…*, the menu, or `polyglot ssh://me@box/~/project`): browse, open, edit, save, create, rename and delete files on another machine, with quick open, find in files (run with the server's `grep`), Git (the server's `git`) and terminals that open a shell on the server. It uses your own `ssh`, so `~/.ssh/config` hosts, keys, the agent and jump hosts work, and nothing is installed on the server. A password can be typed in the dialog instead; it's kept in memory only. On macOS and Linux all of it shares one SSH connection per host. Language servers and Claude Code stay local and are off for remote files.
- **Tabs** with unsaved-change dots, middle-click to close, drag to reorder.
- **Split editors**: open panes side by side or stacked (`Ctrl+\`, the split buttons, or a tab's menu), show the same file in two panes with separate cursors and scroll, and drag tabs between panes. Drop a tab on the edge of a pane to split it there; drag the gap between panes to resize.
- **Find in files** in the background (respects `.gitignore`), with match case, whole word, regex, include filters, and Replace All.
- **Minimap** beside the editor: a tiny colored rendering of the whole file with the visible region boxed in the language color, git change marks, and find hits. Click or drag to scroll, wheel over it to scroll too. Toggle it with *View: Toggle Minimap*.
- **Quick open** (`Ctrl+P`) with fuzzy matching, **command palette** (`Ctrl+Shift+P`), **go to line** (`Ctrl+G`).
- **Code folding** with Tree-sitter for Rust, Python, JavaScript, TypeScript/TSX, Go, C, C++, Java, C#, Swift, Kotlin, Scala, PHP, Ruby, Lua, Zig, Bash, HTML, CSS, JSON, YAML and TOML, and indentation-based folding for every other language. Click the chevron in the gutter (shown on hover), or use Fold / Unfold / Fold All / Unfold All. Closing brackets and `end` stay visible, decorators stay above the fold, and runs of line comments fold together.
- **Expand / shrink selection** walks the syntax tree: word, contents of the brackets, the brackets, the call, the statement, the block, the function. Without a grammar it steps through word, line and indented block.
- **Editing helpers**: auto-indent, Tab / Shift+Tab block indent, toggle comment for each language, move / duplicate / delete lines, find in file.
- Incremental highlighting: only lines from the first edit onward are re-parsed, so large files stay smooth.
- **Build a feature** (`Ctrl/Cmd+Shift+B` or the sparkle button): describe a feature in plain words and Polyglot builds it into itself. It runs your installed [Claude Code](https://claude.com/claude-code) on Polyglot's own source, rebuilds, commits the change on its own `feature/…` branch, and restarts into the new version with your files reopened. Every feature can be undone from the same window. Needs Claude Code (signed in), Rust, and a Git checkout of Polyglot.
- Consistent colors even where a grammar is sparse: identifiers a grammar leaves unscoped get the theme's call, type or constant color (`name(`, `CamelCase`, `ALL_CAPS`, the name after `fn`/`def`/`class`). Off for shells and config formats, where those guesses would be wrong.
- Polyglot's own grammars live in `assets/syntaxes` and replace bat's version of the same language (Swift so far). `build.rs` bakes them into the binary.
- Auto save, word wrap, zoom, CRLF preserved on save, settings remembered between runs.

## Download

Every push to `main` builds Polyglot for Windows, macOS and Linux and publishes the downloads on the [Releases page](../../releases/latest) (`.github/workflows/release.yml`):

- **Windows (64-bit):** `polyglot-…-windows-x86_64.zip`. Unzip and run `polyglot.exe`.
- **macOS (Apple silicon and Intel):** `polyglot-…-macos-universal.dmg`. Drag Polyglot to Applications. The app is not notarized yet, so on first launch right-click it and choose Open.
- **Linux (x86_64):** `polyglot-…-linux-x86_64.tar.gz`. Extract, then run `./polyglot`, or `./install.sh` to put it in `~/.local/bin` with an app menu entry.

## Build and run

You need Rust 1.85 or newer ([rustup.rs](https://rustup.rs)).

```sh
cargo run --release -- path/to/folder   # or a single file
cargo run --release -- examples/polyglot-demo
```

Once `polyglot` is on your PATH it works like `code`:

```sh
polyglot .            # open the current folder
polyglot apple.py     # open apple.py, creating it if it doesn't exist
polyglot -w notes.md  # stay attached to the terminal until the window closes
```

On Linux you may need `libxkbcommon-x11-0` and a desktop with OpenGL.

## Keyboard shortcuts

| Action | Shortcut |
| --- | --- |
| Command palette | Ctrl/Cmd+Shift+P |
| Go to file | Ctrl/Cmd+P |
| Find in files | Ctrl/Cmd+Shift+F |
| Find in file | Ctrl/Cmd+F |
| Go to line | Ctrl/Cmd+G |
| Save / Save As | Ctrl/Cmd+S / Ctrl/Cmd+Shift+S |
| Close tab | Ctrl/Cmd+W |
| Next / previous tab | Ctrl+Tab / Ctrl+Shift+Tab |
| Toggle comment | Ctrl/Cmd+/ |
| Move line up / down | Alt+Up / Alt+Down |
| Duplicate line | Alt+Shift+Down |
| Delete line | Ctrl/Cmd+Shift+K |
| Fold / unfold | Ctrl+Shift+[ / ] (macOS: Cmd+Alt+[ / ]) |
| Expand / shrink selection | Alt+Shift+Right / Left (macOS: Ctrl+Shift+Cmd+Right / Left) |
| Toggle sidebar | Ctrl/Cmd+B |
| Zoom in / out | Ctrl/Cmd+= / Ctrl/Cmd+- |
| Build a feature | Ctrl/Cmd+Shift+B |
| Split editor right | Ctrl/Cmd+\\ |
| Focus pane 1 / 2 / 3 | Ctrl/Cmd+1 / 2 / 3 |
| Move tab to next / previous pane | Ctrl/Cmd+Alt+Right / Left |
| Suggestions | Ctrl+Space |
| Go to definition | F12 or Ctrl/Cmd+click |
| Rename symbol | F2 |
| Format document | Shift+Alt+F (also on save) |
| Next problem | F8 |
| Start debugging / continue | F5 |
| Stop / restart debugging | Shift+F5 / Ctrl/Cmd+Shift+F5 |
| Step over / into / out | F10 / F11 / Shift+F11 |
| Toggle breakpoint | F9 |
| Debug console | Ctrl/Cmd+Shift+Y |

## Code layout

- `src/app.rs` — window layout, explorer, tabs, editor, palette, search panel, status bar
- `src/highlight.rs` — grammar detection and incremental syntax highlighting
- `src/workspace.rs` — folder listing, file index, background find-in-files
- `src/syntax_tree.rs` — Tree-sitter parsers (loaded lazily), fold ranges, expand selection
- `src/edit_ops.rs` — text operations (indent, comment, move lines), with unit tests
- `src/minimap.rs` — the minimap beside the editor, with unit tests
- `src/icons.rs` — vector icons
- `src/claude_cli.rs`, `src/forge.rs`, `src/forge_ui.rs` — the Build a feature window and its pipeline
- `src/split.rs` — split editor layout (groups, panes, moving tabs), with unit tests
- `src/remote.rs`, `src/remote_ui.rs` — remote folders over SSH (`ssh://` paths, local-or-remote file calls, the connect dialog)
- `src/lsp.rs` — language server client: server discovery, lazy start/stop, JSON-RPC over stdio, position conversion, snippets, text edits (formatting, rename)
- `src/debugger.rs` — Debug Adapter Protocol client: adapter discovery, launch.json, builds, sessions; `src/debug_ui.rs` — the Debug view, console and toolbar

## Roadmap

- More LSP: find references, signature help, code actions, format selection
- Split editors, minimap, integrated terminal, git status in the explorer
