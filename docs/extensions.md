# Polyglot extensions

An extension adds languages, grammars, color themes, snippets, language servers and
commands to Polyglot without changing Polyglot itself. Extensions are plain folders with a
JSON manifest: Polyglot never loads code from them, and their commands only run when you
pick one from the command palette, the Extensions panel, or its shortcut.

## Where they live

```
~/.config/polyglot/extensions/<id>/extension.json      (macOS and Linux; $XDG_CONFIG_HOME is respected)
%APPDATA%\polyglot\extensions\<id>\extension.json       (Windows)
```

Open the **Extensions** panel with the blocks button at the end of the sidebar switch, or
`Cmd/Ctrl+Shift+X`. From there (or the command palette, under "Extensions:") you can:

- **Create** a new extension from a template (it opens its `extension.json` for editing)
- **Install from folder…** (the folder is copied in) or **from Git URL…** (shallow clone)
- **Turn off / on** an extension, **Uninstall** it, or **Edit manifest**
- **Reload** after editing, without restarting Polyglot

Installing an extension whose id is already installed replaces it, which is how updates work.
Problems (bad JSON, missing files, an unknown shortcut key) show on the extension's card.

Two complete examples are in [`examples/extensions`](../examples/extensions): **Gleam**
(a new language with grammar, snippets, language server and commands) and **Text Tools**
(text commands built from ordinary shell tools).

## The manifest

```json
{
  "id": "gleam",
  "name": "Gleam",
  "version": "0.1.0",
  "description": "Gleam language support",
  "author": "You",
  "contributes": {
    "languages":       [{ "id": "gleam", "name": "Gleam", "extensions": ["gleam"], "lineComment": "//" }],
    "grammars":        ["syntaxes/gleam.sublime-syntax"],
    "themes":          ["themes/"],
    "snippets":        [{ "language": "gleam", "path": "snippets/gleam.json" }],
    "languageServers": [{ "languages": ["gleam"], "command": "gleam", "args": ["lsp"] }],
    "commands":        [{ "title": "Gleam: Run", "run": "gleam run", "languages": ["gleam"], "key": "Ctrl+Alt+R" }]
  }
}
```

Every section is optional. Paths are relative to the extension folder.

### languages

| field | meaning |
| --- | --- |
| `id` | Language id used by language servers, snippets and commands (`"gleam"`) |
| `name` | Name of the grammar that highlights it, exactly as the grammar's `name:` (`"Gleam"`) |
| `extensions` | File extensions, without the dot |
| `filenames` | Whole file names (`"Justfile"`) |
| `lineComment` | Token for Toggle Line Comment (`"//"`) |
| `blockComment` | `["/*", "*/"]` |

Files an extension claims use its language first, even if a built-in grammar also matches.

### grammars

Sublime Text `.sublime-syntax` files, or folders of them. A grammar with the same `name` as a
built-in one replaces it. (`.tmLanguage` files can be converted with Sublime Text or
`syntect`'s tools.)

### themes

TextMate `.tmTheme` files, or folders of them. They appear in **Preferences: Color Theme**
under the name inside the file.

### snippets

VS Code style snippet files (comments allowed):

```json
{
  "Public function": {
    "prefix": "pubfn",
    "body": ["pub fn ${1:name}() -> ${2:Nil} {", "  $0", "}"],
    "description": "pub fn"
  }
}
```

`language` is a language id, a grammar name, or `"*"` for every file. Snippets show in the
suggestion list as you type, next to the language server's suggestions, and also in files
that have no language server. `$1`, `${1:default}` are tab stops, `$0` is the final cursor.

### languageServers

A server for one or more language ids, started the same way as the built-in ones (lazily,
one per project root). A `command` starting with `./` points into the extension's folder.
Order of precedence: `~/.config/polyglot/lsp.json`, then extensions, then the built-in list.

### commands

| field | meaning |
| --- | --- |
| `title` | Shown in the command palette |
| `run` | Shell command line (see variables below) |
| `output` | Where its output goes (below). Default `"terminal"` |
| `cwd` | `"workspace"` (default) or `"file"` (the file's folder) |
| `languages` | Only offer it for these language ids or grammar names |
| `key` | Shortcut, e.g. `"Ctrl+Alt+R"`, `"Cmd+Shift+F"` (`Cmd` is Ctrl off macOS), `"F5"`. Built-in shortcuts win over extension ones |
| `save` | Save the file first |

Outputs:

- `terminal`: runs in a new terminal tab
- `replaceSelection`: the selection (or the whole file) goes to stdin, stdout replaces it
- `replaceDocument`: the whole file goes to stdin, stdout replaces it (formatters)
- `insert`: stdout is inserted at the cursor
- `newFile`: stdout opens in a new untitled tab
- `message`: stdout is shown as a notification

For the captured outputs, stdin is the selection, or the whole file when nothing is selected.
If the command fails, its error output is shown and the file is left alone; if the file was
edited while the command ran, the output is not applied.

Variables: `${file}`, `${fileDirname}`, `${fileBasename}`, `${fileBasenameNoExtension}`,
`${fileExtname}`, `${workspaceFolder}`, `${lineNumber}`, `${selectedText}`, `${extensionPath}`.
They are inserted as is, so quote paths that may contain spaces: `python3 "${file}"`.
