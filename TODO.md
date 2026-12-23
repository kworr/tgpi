# TODO

## Optional: replace formatter placeholders with structural restoration

`markdown_to_telegram_html` now uses a per-run marker namespace absent from the source. A future refactoring can remove string sentinels for literal code regions, fenced code blocks, and inline code spans entirely.

Use structured segments or source positions and restore them in one pass. Source text then cannot collide with internal markers by construction, and inserted content cannot be processed again by later restoration iterations.

Preserve the existing opaque `<pre>`/`<code>` behavior, entity spellings, and Markdown code-span boundaries. Keep regressions for marker-like source text, cross-marker-boundary forgery, nested literal regions, early code restoration, and exponential expansion.
