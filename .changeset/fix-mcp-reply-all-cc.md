---
"@googleworkspace/cli": patch
---

fix(mcp): `gmail_reply` with `reply_all` keeps the original CC on CC.

The MCP tool built its own recipient list and put the original From, To and
CC all on To, so CC recipients were promoted to To. It skipped the self-reply
handling and the To/CC/BCC de-duplication of `gmail +reply-all`, too. Both now
share one recipient function (`reply_recipients`), so `gmail_reply` follows the
same reply-all semantics as the CLI helper: To is the original Reply-To (or
From), the original To and CC stay on CC, the user's primary address and From
alias are excluded, a reply to one's own message goes back to its original
recipients, and duplicates are dropped across fields (To > CC > BCC). Related
to upstream googleworkspace/cli#911.
