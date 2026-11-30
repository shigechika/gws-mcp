---
"@googleworkspace/cli": patch
---

fix(mcp): `gmail_reply` with `reply_all` keeps the original CC on CC.

The MCP tool built its own recipient list and put the original From, To and
CC all on To, so CC recipients were promoted to To. It skipped the self-reply
handling and the To/CC/BCC de-duplication of `gmail +reply-all`, too. It now
builds the recipients with the same functions as the CLI helper
(`reply_recipients`), so `gmail_reply` follows the same reply-all semantics: To is the original Reply-To (or
From), the original To and CC stay on CC, the user's primary address and From
alias are excluded, a reply to one's own message goes back to its original
recipients, and duplicates are dropped across fields (To > CC > BCC). When nobody is left on
To (the Reply-To was the user, or a message sent only to oneself), the original CC
recipients become To instead of the reply failing (the caller's extra `cc` stays
on CC and is never promoted). Reply-all now fails when the user's own address
cannot be read, like `gmail +reply-all`, instead of risking mail to oneself. Related
to upstream googleworkspace/cli#911.
