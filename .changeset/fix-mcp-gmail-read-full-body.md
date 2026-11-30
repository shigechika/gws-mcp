---
"@googleworkspace/cli": patch
---

fix(mcp): `gmail_read` returns the full body instead of the snippet.

A message with no text/plain part (HTML only) came back as the Gmail snippet,
about 200 characters and cut mid-word, with no sign that content was missing;
a one-line text/plain stub was returned even when the HTML part held the real
message; and `html: true` was the only way to get the HTML. The body is now the
text/plain part, or the HTML part rendered to text with the `html2text` crate
(html5ever) when text/plain is missing or a stub (under 120 characters and less than a
third of the visible HTML text): document and inline CSS are applied, so hidden preview text and padding
(`display:none`, `[hidden]`) are left out; links are listed as footnotes;
tables lose their borders; `<pre>` keeps its whitespace. A new `body_source`
field says where the body came from (`text/plain`, `text/html` or `snippet`).
Related to upstream googleworkspace/cli#889.
