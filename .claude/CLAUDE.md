# Splat

## Doku

- Vor Änderungen am Code die passenden Abschnitte in `docs/development.md` lesen: Aufbau, Datenfluss, „Rules in the controller“, neue Befehle, Übersetzungen, Testbefehle.
- `docs/glossary.md` erklärt die Begriffe im Code, `docs/partial-parse.md` die Regeln für `incremental.rs` und für comrak-Updates.

## Release

- „Release“ heisst immer alle drei Wege: GitHub, Mac App Store und Homebrew. Die „Release checklist“ in `docs/development.md` vollständig abarbeiten, ohne für den App Store eigens zu fragen; `make appstore-submit` gehört dazu.
- Sven gibt vorher zwei Texte frei, jeweils Deutsch und Englisch: `RELEASE_NOTES.md` und „Neue Funktionen“ für `assets/app-store/whats-new.json`. Erst danach übersetzen und bauen.
- `make appstore-publish` erst auf Svens ausdrückliches Wort nach Apples Freigabe, da es sich nicht zurücknehmen lässt. Rechtliche Erklärungen und Verträge bestätigt nur er.
- Der API-Schlüssel steht in Variablen aus `~/.zshrc`; nicht interaktive Shells brauchen `zsh -ic 'make appstore-submit'`.

## Code-Navigation

- Für Rust-Code das LSP-Tool (Plugin `rust-analyzer-lsp`) nutzen, wo es um die Bedeutung eines Symbols geht: Definition, alle Verwendungen, Implementierungen eines Traits, Aufrufer und Aufgerufene, Typ eines Ausdrucks. Insbesondere vor dem Umbenennen, Entfernen oder Ändern einer Signatur `findReferences` verwenden und mit `rg` ergänzen.
- Das LSP sieht keinen Code hinter `#[cfg(feature = "selftest")]`, also nichts in `src/editor/selftest/`. Verwendungen dort findet nur `rg -w <name> src crates`.
- `rg` bleibt richtig für Freitext, Kommentare, Übersetzungstabellen, Nicht-Rust-Dateien und einfache Treffer, `ast-grep` für Strukturmuster.
- Ist das LSP-Tool nicht geladen, zuerst per ToolSearch `select:LSP` holen. Liefert es einen Fehler oder unerwartet nichts (etwa während der Server noch indiziert), mit `rg` gegenprüfen, statt daraus „keine Verwendungen“ zu schliessen.
- LSP-Ergebnisse ersetzen weder `make check` noch die Tests.
