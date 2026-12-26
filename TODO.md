# TODO

## Optional: remove formatter placeholder strings after unified scanning

`src/format/scanner.rs` now assigns literal, fenced, and inline source regions in one pass. Final LC/CB/IC restoration still uses per-run string markers and global replacement.

A future refactoring can carry structured segments through the remaining Markdown passes and render them directly. This would eliminate sentinels and repeated replacement entirely.

Preserve the existing opaque `<pre>`/`<code>` behavior, entity spellings, Markdown code-span boundaries, and regressions for marker-like source text, cross-marker-boundary forgery, nested regions, and exponential expansion.
