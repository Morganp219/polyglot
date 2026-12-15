#!/bin/sh
# Installs Polyglot for the current user: ~/.local/bin/polyglot and an app menu entry.
set -e
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$HOME/.local/bin" "$HOME/.local/share/applications"
install -m 755 "$here/polyglot" "$HOME/.local/bin/polyglot"
sed "s|^Exec=polyglot|Exec=$HOME/.local/bin/polyglot|" "$here/polyglot.desktop" > "$HOME/.local/share/applications/polyglot.desktop"
echo "Installed to $HOME/.local/bin/polyglot"
case ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) echo "Add ~/.local/bin to your PATH to run 'polyglot' from a terminal." ;; esac
