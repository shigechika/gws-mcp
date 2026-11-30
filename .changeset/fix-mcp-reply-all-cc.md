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
To (the Reply-To was the user, or a message sent only to oneself), the original
To/CC recipients become To instead of the reply failing (the caller's extra `cc` stays
on CC and is never promoted). Reply-all now fails when the user's own address
cannot be read, like `gmail +reply-all`, instead of risking mail to oneself. Related
to upstream googleworkspace/cli#911.

All of the user's send-as addresses now count as "self": a message sent from a
non-default alias is treated as the user's own (its recipients are replied to,
the alias is not put on To), and those addresses are excluded from To/CC. A
single (non reply-all) reply to the user's own message also goes to the
original recipients, as Gmail web does, and a note to oneself is answered to
oneself (reply-all too). The caller's extra `cc` never includes the user's own
addresses. The reply is sent from the send-as
identity the original was sent from or addressed to, falling back to the
default identity. The CLI `+reply` is unchanged.

When a reply-all leaves nobody on To because the Reply-To is the user's own
address, the original sender (unless it is the user) is answered together with
the original To and CC. A single reply to the user's own message falls back from the
original To to its CC, then to the user (CC-only or Bcc-only messages). Send-as
aliases whose verification is still pending are not used as From, and the
sendAs list is read once per reply; the reply fails if it cannot be read,
rather than mis-addressing a message sent from an alias. The fork-only code stays in the MCP bridge
blocks at the end of the files.

The reply comes from the alias the original was sent to, as Gmail web does with
"Reply from the same address the message was sent to"; the user's Gmail setting
is not read. The sendAs list (and, for reply-all, the profile) is required, so a
reply fails rather than guess when either cannot be read.
