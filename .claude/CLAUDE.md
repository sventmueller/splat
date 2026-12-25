# Splat

## Doku

- Vor Änderungen am Code die passenden Abschnitte in `docs/development.md` lesen: Aufbau, Datenfluss, „Rules in the controller“, neue Befehle, Übersetzungen, Testbefehle.
- `docs/glossary.md` erklärt die Begriffe im Code, `docs/partial-parse.md` die Regeln für `incremental.rs` und für comrak-Updates.

## Code-Navigation

- Für Rust-Code das LSP-Tool (Plugin `rust-analyzer-lsp`) nutzen, wo es um die Bedeutung eines Symbols geht: Definition, alle Verwendungen, Implementierungen eines Traits, Aufrufer und Aufgerufene, Typ eines Ausdrucks. Insbesondere vor dem Umbenennen, Entfernen oder Ändern einer Signatur `findReferences` verwenden und mit `rg` ergänzen.
- Das LSP sieht keinen Code hinter `#[cfg(feature = "selftest")]`, also nichts in `src/editor/selftest/`. Verwendungen dort findet nur `rg -w <name> src crates`.
- `rg` bleibt richtig für Freitext, Kommentare, Übersetzungstabellen, Nicht-Rust-Dateien und einfache Treffer, `ast-grep` für Strukturmuster.
- Ist das LSP-Tool nicht geladen, zuerst per ToolSearch `select:LSP` holen. Liefert es einen Fehler oder unerwartet nichts (etwa während der Server noch indiziert), mit `rg` gegenprüfen, statt daraus „keine Verwendungen“ zu schliessen.
- LSP-Ergebnisse ersetzen weder `make check` noch die Tests.
