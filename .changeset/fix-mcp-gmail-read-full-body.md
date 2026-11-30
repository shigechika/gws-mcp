---
"@googleworkspace/cli": patch
---

fix(mcp): `gmail_read` returns the full body instead of the snippet.

A message with no text/plain part (HTML only) came back as the Gmail snippet,
about 200 characters and cut mid-word, with no sign that content was missing;
a one-line text/plain stub was returned even when the HTML part held the real
message; and `html: true` was the only way to get the HTML. The body is now the
text/plain part, or the HTML part converted to text when text/plain is missing
or much shorter: block elements become line breaks, list items bullets, link
targets are kept as `text <url>`, named and numeric entities are decoded, and
`<head>`/`<style>`/`<script>` and hidden elements (`display:none`, `hidden`)
are dropped; `<pre>` keeps its whitespace and table cells are separated. A new `body_source` field says where
the body came from (`text/plain`, `text/html` or `snippet`). Related to
upstream googleworkspace/cli#889.
