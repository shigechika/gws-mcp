// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::Helper;
pub mod forward;
pub mod read;
pub mod reply;
pub mod send;
pub mod triage;
pub mod watch;

use forward::handle_forward;
use read::handle_read;
use reply::handle_reply;
use send::handle_send;
use triage::handle_triage;
use watch::handle_watch;

pub(super) use crate::auth;
pub(super) use crate::error::GwsError;
pub(super) use crate::executor;
use crate::output::sanitize_for_terminal;
pub(super) use anyhow::Context;
pub(super) use base64::Engine as _;
/// URL-safe base64 decoder accepting both padded and unpadded input (Gmail API omits padding).
pub(super) const URL_SAFE_LENIENT: base64::engine::GeneralPurpose =
    base64::engine::GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        base64::engine::general_purpose::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
#[cfg(test)]
pub(super) use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
pub(super) use clap::{Arg, ArgAction, ArgMatches, Command};
pub(super) use mail_builder::headers::address::Address as MbAddress;
pub(super) use serde::Serialize;
pub(super) use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;

pub struct GmailHelper;

/// Broad scope used by reply/forward handlers for both message metadata
/// fetching and the final send/draft operation. Covers `messages.send`,
/// `drafts.create`, and read access in a single token.
pub(super) const GMAIL_SCOPE: &str = "https://www.googleapis.com/auth/gmail.modify";
pub(super) const GMAIL_READONLY_SCOPE: &str = "https://www.googleapis.com/auth/gmail.readonly";
pub(super) const PUBSUB_SCOPE: &str = "https://www.googleapis.com/auth/pubsub";

/// Strip ASCII control characters (0x00–0x1F, 0x7F) from a string.
///
/// Defense-in-depth: mail-builder uses structured types for headers which
/// prevents most injection, but email addresses are written as raw bytes
/// inside angle brackets. Stripping control characters at the parse boundary
/// closes any residual CRLF/null-byte injection vectors before data reaches
/// mail-builder.
fn sanitize_control_chars(s: &str) -> String {
    s.chars().filter(|c| !c.is_ascii_control()).collect()
}

/// A parsed RFC 5322 mailbox: optional display name + email address.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Mailbox {
    pub name: Option<String>,
    pub email: String,
}

impl Mailbox {
    /// Parse a single address like `"Alice <alice@example.com>"` or `"alice@example.com"`.
    ///
    /// Intentionally total (never fails): this parses both user CLI input and
    /// Gmail API header values. API headers are already server-validated, so
    /// returning `Result` would force unnecessary error handling at every parse site.
    /// User-input validation happens at the `Config` boundary (non-empty `--to`);
    /// syntactic email validation is left to the Gmail API.
    pub fn parse(raw: &str) -> Self {
        let raw = raw.trim();
        if let Some(start) = raw.rfind('<') {
            if let Some(end) = raw[start..].find('>') {
                let email = sanitize_control_chars(raw[start + 1..start + end].trim());
                let name_part = raw[..start].trim();
                let name = if name_part.is_empty() {
                    None
                } else {
                    // Strip surrounding quotes: "Alice Smith" → Alice Smith
                    let unquoted = name_part
                        .strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                        .unwrap_or(name_part);
                    Some(sanitize_control_chars(unquoted))
                };
                return Self { name, email };
            }
        }
        Self {
            name: None,
            email: sanitize_control_chars(raw),
        }
    }

    /// Parse a comma-separated address list, respecting quoted strings.
    /// Empty-email entries (e.g. from trailing commas) are filtered out.
    pub fn parse_list(raw: &str) -> Vec<Self> {
        split_raw_mailbox_list(raw)
            .into_iter()
            .map(Mailbox::parse)
            .filter(|m| !m.email.is_empty())
            .collect()
    }

    /// Lowercase email for case-insensitive comparison.
    pub fn email_lowercase(&self) -> String {
        self.email.to_lowercase()
    }
}

/// Display format for logging and plain-text message bodies (not RFC 5322 headers).
/// Does not quote display names containing specials; mail-builder handles header serialization.
impl std::fmt::Display for Mailbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.name {
            Some(name) => write!(f, "{} <{}>", name, self.email),
            None => write!(f, "{}", self.email),
        }
    }
}

/// Convert a single `Mailbox` to a `mail_builder::Address`.
pub(super) fn to_mb_address(mailbox: &Mailbox) -> MbAddress<'_> {
    MbAddress::new_address(mailbox.name.as_deref(), &mailbox.email)
}

/// Convert a slice of `Mailbox` to a `mail_builder::Address` (list).
pub(crate) fn to_mb_address_list(mailboxes: &[Mailbox]) -> MbAddress<'_> {
    MbAddress::new_list(mailboxes.iter().map(to_mb_address).collect())
}

/// Strip angle brackets from a message ID: `"<abc@example.com>"` → `"abc@example.com"`.
pub(super) fn strip_angle_brackets(id: &str) -> &str {
    id.trim()
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(id.trim())
}

/// Metadata for an attachment or inline image from the original message's MIME payload.
///
/// Binary data is NOT stored here — it is fetched separately via `fetch_original_parts`
/// after the metadata parse, using the `attachment_id`.
#[derive(Debug, Clone)]
pub(super) struct OriginalPart {
    /// Filename from the MIME part. Synthesized as `"part-{index}.{ext}"` when absent.
    pub filename: String,
    /// MIME content type (e.g., `"image/png"`, `"application/pdf"`).
    pub content_type: String,
    /// Size in bytes from the Gmail API `body.size` field.
    pub size: u64,
    /// Gmail API attachment ID for fetching binary data.
    pub attachment_id: String,
    /// Content-ID for inline images (bare, no angle brackets).
    /// When present, the part is an inline image referenced via `cid:` URLs in the HTML body.
    /// When absent, the part is a regular file attachment.
    pub content_id: Option<String>,
}

impl OriginalPart {
    /// Whether this part is an inline image (has a Content-ID and is not explicitly
    /// `Content-Disposition: attachment`) vs a regular file attachment.
    pub fn is_inline(&self) -> bool {
        self.content_id.is_some()
    }
}

/// A parsed Gmail message fetched via the API, used as context for reply/forward.
///
/// `from` is always populated — `parse_original_message` returns an error when
/// `From` is missing. `body_text` always has a value — it falls back to the
/// message snippet when no `text/plain` MIME part is found. Semantically optional
/// fields (`cc`, `reply_to`, `date`, `body_html`) use `Option` so the compiler
/// enforces absence checks.
#[derive(Default, Serialize)]
pub(super) struct OriginalMessage {
    pub thread_id: Option<String>,
    /// Bare message ID (no angle brackets), e.g. `"abc@example.com"`.
    pub message_id: String,
    /// Bare message IDs (no angle brackets) forming the references chain.
    pub references: Vec<String>,
    pub from: Mailbox,
    /// Multiple Reply-To addresses are allowed per RFC 5322.
    pub reply_to: Option<Vec<Mailbox>>,
    pub to: Vec<Mailbox>,
    pub cc: Option<Vec<Mailbox>>,
    pub subject: String,
    pub date: Option<String>,
    pub body_text: String,
    pub body_html: Option<String>,
    /// Attachments and inline images from the original MIME payload (metadata only).
    /// Binary data is fetched separately via `fetch_original_parts`.
    #[serde(skip_serializing)]
    pub parts: Vec<OriginalPart>,
}

impl OriginalMessage {
    /// Placeholder used for `--dry-run` to avoid requiring auth/network.
    pub(super) fn dry_run_placeholder(message_id: &str) -> Self {
        Self {
            thread_id: Some(format!("thread-{message_id}")),
            message_id: format!("{message_id}@example.com"),
            from: Mailbox::parse("sender@example.com"),
            to: vec![Mailbox::parse("you@example.com")],
            subject: "Original subject".to_string(),
            date: Some("Thu, 1 Jan 2026 00:00:00 +0000".to_string()),
            body_text: "Original message body".to_string(),
            body_html: Some("<p>Original message body</p>".to_string()),
            ..Default::default()
        }
    }
}

/// Raw header values extracted from the Gmail API payload, before parsing into
/// structured types. Intermediate step: JSON headers → this → `OriginalMessage`.
#[derive(Default)]
struct ParsedMessageHeaders {
    from: String,
    reply_to: String,
    to: String,
    cc: String,
    subject: String,
    date: String,
    message_id: String,
    references: String,
}

fn append_header_value(existing: &mut String, value: &str) {
    if !existing.is_empty() {
        existing.push(' ');
    }
    existing.push_str(value);
}

fn append_address_list_header_value(existing: &mut String, value: &str) {
    if value.is_empty() {
        return;
    }

    if !existing.is_empty() {
        existing.push_str(", ");
    }
    existing.push_str(value);
}

fn parse_message_headers(headers: &[Value]) -> ParsedMessageHeaders {
    let mut parsed = ParsedMessageHeaders::default();

    for header in headers {
        let name = header.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let value = header.get("value").and_then(|v| v.as_str()).unwrap_or("");

        // RFC 5322 §1.2.2: header field names are case-insensitive. Gmail
        // preserves the sender's original casing, so `"CC"` from
        // Exchange/Outlook would fall through a case-sensitive match and
        // silently drop CC recipients in +reply-all (upstream #642).
        match name.to_ascii_lowercase().as_str() {
            "from" => parsed.from = value.to_string(),
            "reply-to" => append_address_list_header_value(&mut parsed.reply_to, value),
            "to" => append_address_list_header_value(&mut parsed.to, value),
            "cc" => append_address_list_header_value(&mut parsed.cc, value),
            "subject" => parsed.subject = value.to_string(),
            "date" => parsed.date = value.to_string(),
            "message-id" => parsed.message_id = value.to_string(),
            "references" => append_header_value(&mut parsed.references, value),
            _ => {}
        }
    }

    parsed
}

/// Convert an empty string to `None`, or apply `f` to the non-empty string.
fn non_empty_then<T>(s: &str, f: impl FnOnce(&str) -> T) -> Option<T> {
    if s.is_empty() {
        None
    } else {
        Some(f(s))
    }
}

/// Convert an empty slice to `None`, non-empty to `Some(slice)`.
pub(super) fn non_empty_slice<T>(s: &[T]) -> Option<&[T]> {
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn parse_original_message(msg: &Value) -> Result<OriginalMessage, GwsError> {
    let thread_id = msg
        .get("threadId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from);

    let snippet = msg
        .get("snippet")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let parsed_headers = msg
        .get("payload")
        .and_then(|p| p.get("headers"))
        .and_then(|h| h.as_array())
        .map(|headers| parse_message_headers(headers))
        .unwrap_or_default();

    if parsed_headers.from.is_empty() {
        return Err(GwsError::Other(anyhow::anyhow!(
            "Message is missing From header"
        )));
    }

    let message_id = strip_angle_brackets(&parsed_headers.message_id);
    if message_id.is_empty() {
        return Err(GwsError::Other(anyhow::anyhow!(
            "Message is missing Message-ID header"
        )));
    }

    let PayloadContents {
        body_text: extracted_text,
        body_html,
        parts: original_parts,
    } = msg
        .get("payload")
        .map(extract_payload_contents)
        .unwrap_or_default();

    let body_text = extracted_text.unwrap_or(snippet);

    // Parse references: split on whitespace and strip any angle brackets, producing bare IDs
    let references = parsed_headers
        .references
        .split_whitespace()
        .map(|id| strip_angle_brackets(id).to_string())
        .filter(|id| !id.is_empty())
        .collect();

    let reply_to = non_empty_then(&parsed_headers.reply_to, Mailbox::parse_list);
    let cc = non_empty_then(&parsed_headers.cc, Mailbox::parse_list);
    let date = Some(parsed_headers.date).filter(|s| !s.is_empty());

    Ok(OriginalMessage {
        thread_id,
        message_id: message_id.to_string(),
        references,
        from: Mailbox::parse(&parsed_headers.from),
        reply_to,
        to: Mailbox::parse_list(&parsed_headers.to),
        cc,
        subject: parsed_headers.subject,
        date,
        body_text,
        body_html,
        parts: original_parts,
    })
}

pub(super) async fn fetch_message_metadata(
    client: &reqwest::Client,
    token: &str,
    message_id: &str,
) -> Result<OriginalMessage, GwsError> {
    let url = format!(
        "https://gmail.googleapis.com/gmail/v1/users/me/messages/{}",
        crate::validate::encode_path_segment(message_id)
    );

    let resp = crate::client::send_with_retry(|| {
        client
            .get(&url)
            .bearer_auth(token)
            .query(&[("format", "full")])
    })
    .await
    .map_err(|e| GwsError::Other(anyhow::anyhow!("Failed to fetch message: {e}")))?;

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let body = resp
            .text()
            .await
            .unwrap_or_else(|_| "(error body unreadable)".to_string());
        return Err(build_api_error(
            status,
            &body,
            &format!("Failed to fetch message {message_id}"),
        ));
    }

    let msg: Value = resp
        .json()
        .await
        .map_err(|e| GwsError::Other(anyhow::anyhow!("Failed to parse message: {e}")))?;

    parse_original_message(&msg)
}

/// Build a `GwsError::Api` from an HTTP error response body, parsing the
/// Google JSON error format when possible. Modeled after the executor's
/// `handle_error_response`, extracting message, reason, and enable URL.
pub(super) fn build_api_error(status: u16, body: &str, context: &str) -> GwsError {
    let err_json: Option<Value> = serde_json::from_str(body).ok();
    let err_obj = err_json.as_ref().and_then(|v| v.get("error"));
    let message = err_obj
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
        .unwrap_or(body)
        .to_string();
    let reason = err_obj
        .and_then(|e| e.get("errors"))
        .and_then(|e| e.as_array())
        .and_then(|arr| arr.first())
        .and_then(|e| e.get("reason"))
        .and_then(|r| r.as_str())
        .or_else(|| {
            err_obj
                .and_then(|e| e.get("reason"))
                .and_then(|r| r.as_str())
        })
        .unwrap_or("unknown")
        .to_string();
    let enable_url = if reason == "accessNotConfigured" {
        crate::executor::extract_enable_url(&message)
    } else {
        None
    };
    GwsError::Api {
        code: status,
        message: format!("{context}: {message}"),
        reason,
        enable_url,
    }
}

#[derive(Debug)]
struct SendAsIdentity {
    mailbox: Mailbox,
    is_default: bool,
}

/// Fetch all send-as identities from the Gmail settings API.
async fn fetch_send_as_identities(
    client: &reqwest::Client,
    token: &str,
) -> Result<Vec<SendAsIdentity>, GwsError> {
    let resp = crate::client::send_with_retry(|| {
        client
            .get("https://gmail.googleapis.com/gmail/v1/users/me/settings/sendAs")
            .bearer_auth(token)
    })
    .await
    .map_err(|e| GwsError::Other(anyhow::anyhow!("Failed to fetch sendAs settings: {e}")))?;

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let body = resp
            .text()
            .await
            .unwrap_or_else(|_| "(error body unreadable)".to_string());
        return Err(build_api_error(
            status,
            &body,
            "Failed to fetch sendAs settings",
        ));
    }

    let body: Value = resp
        .json()
        .await
        .map_err(|e| GwsError::Other(anyhow::anyhow!("Failed to parse sendAs response: {e}")))?;

    Ok(parse_send_as_response(&body))
}

/// Parse the JSON response from the sendAs.list endpoint into identities.
fn parse_send_as_response(body: &Value) -> Vec<SendAsIdentity> {
    let empty = vec![];
    let entries = body
        .get("sendAs")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty);

    entries
        .iter()
        .filter_map(|entry| {
            let email = entry.get("sendAsEmail")?.as_str()?;
            let display_name = entry
                .get("displayName")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            // Build a formatted address string so Mailbox::parse applies
            // sanitize_control_chars, consistent with all other Mailbox creation paths.
            let raw = match display_name {
                Some(name) => format!("{name} <{email}>"),
                None => email.to_string(),
            };
            let is_default = entry
                .get("isDefault")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Some(SendAsIdentity {
                mailbox: Mailbox::parse(&raw),
                is_default,
            })
        })
        .collect()
}

/// Given pre-fetched send-as identities, resolve the `From` address.
///
/// - `from` is `None` → returns the default send-as identity (or `None` if
///   no default exists in the list)
/// - `from` has bare emails → enriches with send-as display names (mailboxes
///   that already have a display name pass through unchanged)
fn resolve_sender_from_identities(
    from: Option<&[Mailbox]>,
    identities: &[SendAsIdentity],
) -> Option<Vec<Mailbox>> {
    match from {
        // No from provided → use default identity.
        None => identities
            .iter()
            .find(|id| id.is_default)
            .map(|id| vec![id.mailbox.clone()]),
        // Enrich bare emails (no display name) from the send-as list.
        // Mailboxes that already have a display name pass through unchanged.
        Some(addrs) => {
            let enriched: Vec<Mailbox> = addrs
                .iter()
                .map(|m| {
                    if m.name.is_some() {
                        return m.clone();
                    }
                    identities
                        .iter()
                        .find(|id| id.mailbox.email.eq_ignore_ascii_case(&m.email))
                        .map(|id| id.mailbox.clone())
                        .unwrap_or_else(|| m.clone())
                })
                .collect();
            Some(enriched)
        }
    }
}

/// Resolve the `From` address using Gmail send-as identities.
///
/// Fetches send-as settings and enriches the From address with the display name.
/// Degrades gracefully if the API call fails — returns the original `from`
/// addresses unchanged (without display name enrichment), or `Ok(None)` if
/// `from` was not provided.
///
/// Note: this resolves the *sender identity* for the From header only. Callers
/// that need the authenticated user's *primary* email (e.g. reply-all self-dedup)
/// should fetch it separately via `/users/me/profile`, since the default send-as
/// alias may differ from the primary address.
pub(super) async fn resolve_sender(
    client: &reqwest::Client,
    token: &str,
    from: Option<&[Mailbox]>,
) -> Result<Option<Vec<Mailbox>>, GwsError> {
    // All provided mailboxes already have display names — skip API call.
    if let Some(addrs) = from {
        if addrs.iter().all(|m| m.name.is_some()) {
            return Ok(Some(addrs.to_vec()));
        }
    }

    let identities = match fetch_send_as_identities(client, token).await {
        Ok(ids) => ids,
        Err(e) => {
            let hint = if from.is_some() {
                "proceeding with email-only From header"
            } else {
                "Gmail will use your default address"
            };
            eprintln!(
                "Note: could not fetch send-as settings ({}); {hint}",
                sanitize_for_terminal(&e.to_string())
            );
            return Ok(from.map(|addrs| addrs.to_vec()));
        }
    };

    let mut result = resolve_sender_from_identities(from, &identities);

    // When the resolved identity has no display name (common for Workspace accounts
    // where the primary address inherits its name from the organization directory),
    // try the People API as a fallback. This requires the `profile` scope, which
    // may not be granted — if so, degrade gracefully with a hint.
    if let Some(ref addrs) = result {
        // Only attempt People API for a single address — the API returns one
        // profile name, so it can't meaningfully enrich multiple From addresses.
        if addrs.len() == 1 && addrs[0].name.is_none() {
            let profile_token =
                auth::get_token(&["https://www.googleapis.com/auth/userinfo.profile"]).await;
            match profile_token {
                Err(e) => {
                    // Token acquisition failed — scope likely not granted.
                    eprintln!(
                        "Tip: run `gws auth login` and grant the \"profile\" scope \
                         to include your display name in the From header ({})",
                        sanitize_for_terminal(&e.to_string())
                    );
                }
                Ok(t) => match fetch_profile_display_name(client, &t).await {
                    Ok(Some(name)) => {
                        let raw = format!("{name} <{}>", addrs[0].email);
                        result = Some(vec![Mailbox::parse(&raw)]);
                    }
                    Ok(None) => {}
                    Err(e)
                        if matches!(
                            &e,
                            GwsError::Api {
                                code: 401 | 403,
                                ..
                            }
                        ) =>
                    {
                        // Access token was minted without the profile scope, or
                        // the scope was revoked. If `gws auth status` shows
                        // `userinfo.profile` in `scopes`, re-running
                        // `gws auth login` refreshes the cached token and clears
                        // the mismatch; otherwise add the scope explicitly.
                        eprintln!(
                            "Note: userinfo endpoint denied the profile request. \
                             Re-run `gws auth login` to refresh credentials; if the \
                             \"profile\" scope is missing from `gws auth status`, \
                             grant it there. Sending From header without display name."
                        );
                    }
                    Err(e) => {
                        eprintln!(
                            "Note: could not fetch display name from userinfo endpoint ({})",
                            sanitize_for_terminal(&e.to_string())
                        );
                    }
                },
            }
        }
    }

    Ok(result)
}

/// Fetch the authenticated user's display name from the OIDC userinfo endpoint.
/// Requires a token carrying the `userinfo.profile` (or standard `profile`) scope.
///
/// Upstream #644: the previous implementation used People API
/// (`/people/me?personFields=names`), which returns 403 for some personal
/// Gmail accounts even when `userinfo.profile` is granted — producing a
/// misleading "grant the profile scope" tip for users who already had it.
/// The OIDC userinfo endpoint accepts the same `userinfo.profile` scope
/// and responds uniformly across Workspace and personal accounts.
async fn fetch_profile_display_name(
    client: &reqwest::Client,
    token: &str,
) -> Result<Option<String>, GwsError> {
    let resp = crate::client::send_with_retry(|| {
        client
            .get("https://openidconnect.googleapis.com/v1/userinfo")
            .bearer_auth(token)
    })
    .await
    .map_err(|e| GwsError::Other(anyhow::anyhow!("userinfo request failed: {e}")))?;

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let body = resp
            .text()
            .await
            .unwrap_or_else(|_| "(error body unreadable)".to_string());
        return Err(build_api_error(status, &body, "userinfo request failed"));
    }

    let body: Value = resp
        .json()
        .await
        .map_err(|e| GwsError::Other(anyhow::anyhow!("Failed to parse userinfo response: {e}")))?;

    Ok(parse_profile_display_name(&body))
}

/// Extract the display name from an OIDC userinfo response.
/// The response is a flat object with a top-level `name` string.
fn parse_profile_display_name(body: &Value) -> Option<String> {
    body.get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(sanitize_control_chars)
}

/// Fetch binary data for a single attachment from the Gmail API.
///
/// Calls `GET /users/me/messages/{messageId}/attachments/{attachmentId}`,
/// decodes the base64url `data` field, and returns raw bytes.
async fn fetch_attachment_data(
    client: &reqwest::Client,
    token: &str,
    message_id: &str,
    attachment_id: &str,
) -> Result<Vec<u8>, GwsError> {
    let url = format!(
        "https://gmail.googleapis.com/gmail/v1/users/me/messages/{}/attachments/{}",
        crate::validate::encode_path_segment(message_id),
        crate::validate::encode_path_segment(attachment_id),
    );

    let resp = crate::client::send_with_retry(|| client.get(&url).bearer_auth(token))
        .await
        .map_err(|e| GwsError::Other(anyhow::anyhow!("Failed to fetch attachment: {e}")))?;

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let err = resp
            .text()
            .await
            .unwrap_or_else(|_| "(error body unreadable)".to_string());
        return Err(build_api_error(
            status,
            &err,
            &format!("Failed to fetch attachment {attachment_id} from message {message_id}"),
        ));
    }

    let body: Value = resp
        .json()
        .await
        .map_err(|e| GwsError::Other(anyhow::anyhow!("Failed to parse attachment JSON: {e}")))?;

    let data_str = body.get("data").and_then(|v| v.as_str()).ok_or_else(|| {
        GwsError::Other(anyhow::anyhow!(
            "Attachment response missing 'data' field for {attachment_id}"
        ))
    })?;

    URL_SAFE_LENIENT
        .decode(data_str)
        .map_err(|e| GwsError::Other(anyhow::anyhow!("Failed to decode attachment data: {e}")))
}

/// Fetch binary data for selected original parts, converting them to `Attachment`s.
///
/// Performs a size preflight check using metadata before downloading, then fetches
/// parts sequentially. `existing_bytes` is the cumulative size of user-supplied
/// `--attach` files, counted against the combined size limit.
pub(super) async fn fetch_original_parts(
    client: &reqwest::Client,
    token: &str,
    message_id: &str,
    parts: &[OriginalPart],
    existing_bytes: u64,
) -> Result<Vec<Attachment>, GwsError> {
    // Size preflight: check metadata sizes before downloading anything
    let total_metadata_size: u64 = parts.iter().map(|p| p.size).sum();
    if existing_bytes + total_metadata_size > MAX_TOTAL_ATTACHMENT_BYTES {
        return Err(GwsError::Validation(format!(
            "Original attachments ({:.1} MB) plus user attachments ({:.1} MB) exceed {}MB limit",
            total_metadata_size as f64 / (1024.0 * 1024.0),
            existing_bytes as f64 / (1024.0 * 1024.0),
            MAX_TOTAL_ATTACHMENT_BYTES / (1024 * 1024),
        )));
    }

    eprintln!(
        "Fetching {} original attachment(s) ({:.1} MB)...",
        parts.len(),
        total_metadata_size as f64 / (1024.0 * 1024.0),
    );

    let mut attachments = Vec::with_capacity(parts.len());
    let mut actual_bytes = existing_bytes;

    for part in parts {
        let data = fetch_attachment_data(client, token, message_id, &part.attachment_id).await?;

        actual_bytes += data.len() as u64;
        if actual_bytes > MAX_TOTAL_ATTACHMENT_BYTES {
            return Err(GwsError::Validation(format!(
                "Total attachment size exceeds {}MB limit (after downloading '{}')",
                MAX_TOTAL_ATTACHMENT_BYTES / (1024 * 1024),
                part.filename,
            )));
        }

        attachments.push(Attachment {
            filename: part.filename.clone(),
            content_type: part.content_type.clone(),
            data,
            content_id: part.content_id.clone(),
        });
    }

    Ok(attachments)
}

/// Fetch selected original parts and merge them into an existing attachment list.
///
/// Shared by `+forward` and `+reply`/`+reply-all` handlers. The caller is
/// responsible for filtering `parts` to the desired subset before calling
/// this function.
pub(super) async fn fetch_and_merge_original_parts(
    client: &reqwest::Client,
    token: &str,
    message_id: &str,
    parts: &[OriginalPart],
    attachments: &mut Vec<Attachment>,
) -> Result<(), GwsError> {
    if parts.is_empty() {
        return Ok(());
    }
    let user_bytes: u64 = attachments.iter().map(|a| a.data.len() as u64).sum();
    let fetched = fetch_original_parts(client, token, message_id, parts, user_bytes).await?;
    attachments.extend(fetched);
    Ok(())
}

/// Everything extracted from the MIME payload in a single recursive pass:
/// the plain text body, HTML body, and attachment/inline part metadata.
#[derive(Default)]
struct PayloadContents {
    body_text: Option<String>,
    body_html: Option<String>,
    parts: Vec<OriginalPart>,
}

/// Decode a base64url-encoded text body part, returning the string on success.
fn decode_text_body(data: &str, mime_label: &str) -> Option<String> {
    match URL_SAFE_LENIENT.decode(data) {
        Ok(decoded) => match String::from_utf8(decoded) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!(
                    "Warning: {mime_label} body is not valid UTF-8: {}",
                    sanitize_for_terminal(&e.to_string())
                );
                None
            }
        },
        Err(e) => {
            eprintln!(
                "Warning: {mime_label} body has invalid base64: {}",
                sanitize_for_terminal(&e.to_string())
            );
            None
        }
    }
}

/// Synthesize a filename from the part index and MIME type when no filename is present.
/// e.g., `"image/png"` at index 1 → `"part-1.png"`.
fn synthesize_filename(part_index: usize, mime_type: &str) -> String {
    let ext = mime_type
        .split('/')
        .nth(1)
        .map(|sub| match sub {
            "jpeg" => "jpg",
            "svg+xml" => "svg",
            "octet-stream" => "bin",
            other => other,
        })
        .unwrap_or("bin");
    format!("part-{part_index}.{ext}")
}

/// Sanitize a remote filename: strip ASCII control characters and fall back to
/// a synthesized name if the result is empty. Unlike `--attach` (where we reject
/// bad paths), remote filenames are sender-controlled and should not fail the operation.
fn sanitize_remote_filename(raw: &str, part_index: usize, mime_type: &str) -> String {
    let cleaned: String = raw.chars().filter(|c| !c.is_ascii_control()).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        synthesize_filename(part_index, mime_type)
    } else {
        cleaned.to_string()
    }
}

/// Get a header value from a MIME part's headers array, case-insensitive.
fn get_part_header<'a>(part: &'a Value, name: &str) -> Option<&'a str> {
    part.get("headers")
        .and_then(|h| h.as_array())
        .and_then(|headers| {
            headers.iter().find_map(|h| {
                let n = h.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if n.eq_ignore_ascii_case(name) {
                    h.get("value").and_then(|v| v.as_str())
                } else {
                    None
                }
            })
        })
}

/// Walk the MIME payload tree in a single pass, collecting the text body, HTML body,
/// and metadata for all attachment/inline parts.
fn extract_payload_contents(payload: &Value) -> PayloadContents {
    let mut contents = PayloadContents::default();
    extract_payload_recursive(payload, &mut contents, &mut 0);
    contents
}

fn extract_payload_recursive(
    part: &Value,
    contents: &mut PayloadContents,
    part_counter: &mut usize,
) {
    let mime_type = part.get("mimeType").and_then(|v| v.as_str()).unwrap_or("");

    let filename = part.get("filename").and_then(|v| v.as_str()).unwrap_or("");

    let body = part.get("body");

    let attachment_id = body
        .and_then(|b| b.get("attachmentId"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let body_data = body.and_then(|b| b.get("data")).and_then(|d| d.as_str());

    let body_size = body
        .and_then(|b| b.get("size"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let content_id_header = get_part_header(part, "Content-ID");

    // Primary signal: does this part have fetchable binary data?
    let is_hydratable = !attachment_id.is_empty();

    // A body text part has inline body.data, no attachmentId, no filename, and no Content-ID.
    let is_body_text_part =
        !is_hydratable && filename.is_empty() && content_id_header.is_none() && body_data.is_some();

    if is_body_text_part {
        // body_data is guaranteed Some by the is_body_text_part check above.
        let data = body_data.unwrap();
        if mime_type == "text/plain" && contents.body_text.is_none() {
            contents.body_text = decode_text_body(data, "text/plain");
        } else if mime_type == "text/html" && contents.body_html.is_none() {
            contents.body_html = decode_text_body(data, "text/html");
        }
    } else if is_hydratable {
        // This part has fetchable data — classify as inline or attachment
        let index = *part_counter;
        *part_counter += 1;

        // Classify as inline only when Content-ID is present AND
        // Content-Disposition is not explicitly "attachment". Gmail gives
        // Content-IDs to regular attachments too (e.g., PDFs), so Content-ID
        // alone is not sufficient — we must check disposition.
        let disposition_header = get_part_header(part, "Content-Disposition");
        let explicitly_attachment = disposition_header
            .map(|d| d.to_ascii_lowercase().starts_with("attachment"))
            .unwrap_or(false);

        // Sanitize Content-ID: strip angle brackets and control characters.
        // Content-ID is sender-controlled; CR/LF could inject MIME headers via
        // mail-builder's MessageId, which writes the value raw inside <...>.
        // Treat as absent when the part is explicitly an attachment.
        let content_id = if explicitly_attachment {
            None
        } else {
            content_id_header
                .map(|cid| sanitize_control_chars(strip_angle_brackets(cid)))
                .filter(|cid| !cid.is_empty())
        };

        let resolved_filename = if !filename.is_empty() {
            sanitize_remote_filename(filename, index, mime_type)
        } else {
            synthesize_filename(index, mime_type)
        };

        let sanitized_mime = sanitize_control_chars(mime_type);
        contents.parts.push(OriginalPart {
            filename: resolved_filename,
            content_type: if sanitized_mime.is_empty() {
                "application/octet-stream".to_string()
            } else {
                sanitized_mime
            },
            size: body_size,
            attachment_id: attachment_id.to_string(),
            content_id,
        });
        // Do NOT recurse into hydratable parts. A message/rfc822 attachment or
        // other encapsulated multipart has its own MIME subtree — recursing would
        // incorrectly pull the attached message's body text and nested parts into
        // the top-level message.
    } else {
        // Only recurse into non-hydratable container nodes (multipart/mixed, etc.)
        if let Some(child_parts) = part.get("parts").and_then(|p| p.as_array()) {
            for child in child_parts {
                extract_payload_recursive(child, contents, part_counter);
            }
        }
    }
}

/// Resolve the HTML body for quoting or forwarding: use the original HTML
/// body if available, otherwise escape the plain text and convert newlines
/// to `<br>` tags.
pub(super) fn resolve_html_body(original: &OriginalMessage) -> String {
    match &original.body_html {
        Some(html) => html.clone(),
        None => html_escape(&original.body_text)
            .lines()
            .collect::<Vec<_>>()
            .join("<br>\r\n"),
    }
}

/// Escape `&`, `<`, `>`, `"`, `'` for safe embedding in HTML.
pub(super) fn html_escape(text: &str) -> String {
    // `&` must be replaced first to avoid double-escaping the other replacements.
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Split an RFC 5322 mailbox list on commas, respecting quoted strings.
/// Returns raw string slices — use `Mailbox::parse_list` for structured parsing.
fn split_raw_mailbox_list(header: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut in_quotes = false;
    let mut start = 0;
    let mut prev_backslash = false;

    for (i, ch) in header.char_indices() {
        match ch {
            '\\' if in_quotes => {
                prev_backslash = !prev_backslash;
                continue;
            }
            '"' if !prev_backslash => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                let token = header[start..i].trim();
                if !token.is_empty() {
                    result.push(token);
                }
                start = i + 1;
            }
            _ => {}
        }
        prev_backslash = false;
    }

    let token = header[start..].trim();
    if !token.is_empty() {
        result.push(token);
    }

    result
}

/// Wrap an email address in an HTML mailto link: `<a href="mailto:e">e</a>`.
///
/// The email is percent-encoded in the href to prevent mailto parameter
/// injection (e.g., `?cc=evil@example.com`) and HTML-escaped in the display text.
pub(super) fn format_email_link(email: &str) -> String {
    use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
    let url_encoded = utf8_percent_encode(email, NON_ALPHANUMERIC);
    let display_escaped = html_escape(email);
    format!("<a href=\"mailto:{url_encoded}\">{display_escaped}</a>")
}

/// Format a `Mailbox` for the reply attribution line with a mailto link.
/// `Mailbox { name: Some("Alice"), email: "alice@example.com" }` →
/// `Alice &lt;<a href="mailto:alice%40example%2Ecom">alice@example.com</a>&gt;`
pub(super) fn format_sender_for_attribution(mailbox: &Mailbox) -> String {
    match &mailbox.name {
        Some(name) => format!(
            "{} &lt;{}&gt;",
            html_escape(name),
            format_email_link(&mailbox.email),
        ),
        None => format_email_link(&mailbox.email),
    }
}

/// Format a slice of mailboxes with mailto links on each address.
/// Used for forward To/CC fields in HTML mode.
pub(super) fn format_address_list_with_links(mailboxes: &[Mailbox]) -> String {
    mailboxes
        .iter()
        .map(format_sender_for_attribution)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Reformat an RFC 2822 date to Gmail's human-friendly attribution style:
/// `"Wed, Mar 4, 2026 at 3:01\u{202f}PM"` (`\u{202f}` = narrow no-break space
/// before AM/PM). Falls back to the raw date (HTML-escaped) if chrono cannot
/// parse it.
pub(super) fn format_date_for_attribution(raw_date: &str) -> String {
    chrono::DateTime::parse_from_rfc2822(raw_date)
        .map(|dt| html_escape(&dt.format("%a, %b %-d, %Y at %-I:%M\u{202f}%p").to_string()))
        .unwrap_or_else(|e| {
            eprintln!(
                "Note: could not parse date as RFC 2822 ({}); using raw value.",
                sanitize_for_terminal(&e.to_string())
            );
            html_escape(raw_date)
        })
}

/// Format the From line for a forwarded message using Gmail's `gmail_sendername` structure.
/// When the address has a display name, it is shown in `<strong>` with the email in a mailto
/// link. Bare emails appear in both positions (matching Gmail's behavior).
pub(super) fn format_forward_from(mailbox: &Mailbox) -> String {
    let display = match &mailbox.name {
        Some(name) => name.as_str(),
        None => &mailbox.email,
    };
    format!(
        "<strong class=\"gmail_sendername\" dir=\"auto\">{}</strong> \
         <span dir=\"auto\">&lt;{}&gt;</span>",
        html_escape(display),
        format_email_link(&mailbox.email),
    )
}

/// Threading headers for reply/forward.
///
/// IDs must be bare (no angle brackets) — `set_threading_headers` passes them to
/// mail-builder which adds angle brackets per RFC 5322. `in_reply_to` is a single
/// message ID (the direct parent); `references` is the full ordered chain.
/// The references chain should be fully assembled via `build_references_chain`
/// before constructing this.
pub(super) struct ThreadingHeaders<'a> {
    pub in_reply_to: &'a str,
    pub references: &'a [String],
}

/// Build the full references chain for threading: existing references + current message ID.
pub(super) fn build_references_chain(original: &OriginalMessage) -> Vec<String> {
    let mut refs = original.references.clone();
    if !original.message_id.is_empty() {
        refs.push(original.message_id.clone());
    }
    refs
}

/// Set threading headers on a `mail_builder::MessageBuilder`.
/// See `ThreadingHeaders` for the bare-ID convention.
pub(super) fn set_threading_headers<'x>(
    mb: mail_builder::MessageBuilder<'x>,
    threading: &ThreadingHeaders<'x>,
) -> mail_builder::MessageBuilder<'x> {
    debug_assert!(
        !threading.in_reply_to.contains('<'),
        "threading IDs must be bare (no angle brackets)"
    );
    debug_assert!(
        threading.references.iter().all(|id| !id.contains('<')),
        "threading IDs must be bare (no angle brackets)"
    );

    use mail_builder::headers::message_id::MessageId;

    let in_reply_to = MessageId::new(threading.in_reply_to);
    let refs = MessageId {
        id: threading
            .references
            .iter()
            .map(|id| id.as_str().into())
            .collect(),
    };

    mb.in_reply_to(in_reply_to).references(refs)
}

/// Apply optional From, CC, and BCC headers to a `MessageBuilder`.
pub(crate) fn apply_optional_headers<'x>(
    mut mb: mail_builder::MessageBuilder<'x>,
    from: Option<&'x [Mailbox]>,
    cc: Option<&'x [Mailbox]>,
    bcc: Option<&'x [Mailbox]>,
) -> mail_builder::MessageBuilder<'x> {
    if let Some(from) = from {
        mb = mb.from(to_mb_address_list(from));
    }
    if let Some(cc) = cc {
        mb = mb.cc(to_mb_address_list(cc));
    }
    if let Some(bcc) = bcc {
        mb = mb.bcc(to_mb_address_list(bcc));
    }
    mb
}

/// Set the body (plain or HTML), add any attachments, and write the finished message to a string.
///
/// When the message is HTML and contains inline parts (with `content_id`), builds a
/// `multipart/related` container so `cid:` references render correctly. Gmail's API
/// rewrites `Content-Disposition: inline` to `attachment` when parts sit in
/// `multipart/mixed`, so the explicit `multipart/related` structure is required.
pub(crate) fn finalize_message(
    mb: mail_builder::MessageBuilder<'_>,
    body: impl Into<String>,
    html: bool,
    attachments: &[Attachment],
) -> Result<String, GwsError> {
    use mail_builder::mime::MimePart;

    let body_str = body.into();
    // Pre-compute plain-text fallback before partitioning so it outlives all MimePart borrows.
    let plain_fallback = if html {
        strip_html_tags(&body_str)
    } else {
        String::new()
    };

    let (inline, regular): (Vec<_>, Vec<_>) = attachments.iter().partition(|a| a.is_inline());

    let mb = if html && !inline.is_empty() {
        // Build multipart/related: HTML body + inline image parts
        let mut related_parts: Vec<MimePart<'_>> =
            vec![MimePart::new("text/html", body_str.as_str())];
        for att in &inline {
            let cid = att
                .content_id
                .as_deref()
                .expect("partitioned by content_id presence");
            related_parts.push(
                MimePart::new(att.content_type.as_str(), att.data.as_slice())
                    .inline()
                    .cid(cid),
            );
        }
        let related = MimePart::new("multipart/related", related_parts);

        if regular.is_empty() {
            // Just multipart/related — no outer mixed wrapper needed
            mb.body(related)
        } else {
            // Wrap in multipart/mixed with regular attachments
            let mut mixed_parts = vec![related];
            for att in &regular {
                mixed_parts.push(
                    MimePart::new(att.content_type.as_str(), att.data.as_slice())
                        .attachment(att.filename.as_str()),
                );
            }
            mb.body(MimePart::new("multipart/mixed", mixed_parts))
        }
    } else if html {
        // HTML body, no inline images.
        // RFC 2046 §5.1.4: multipart/alternative with plain-text fallback first, HTML last.
        let alternative = MimePart::new(
            "multipart/alternative",
            vec![
                MimePart::new("text/plain", plain_fallback.as_str()),
                MimePart::new("text/html", body_str.as_str()),
            ],
        );
        if regular.is_empty() {
            mb.body(alternative)
        } else {
            let mut parts: Vec<MimePart<'_>> = vec![alternative];
            for att in &regular {
                parts.push(
                    MimePart::new(att.content_type.as_str(), att.data.as_slice())
                        .attachment(att.filename.as_str()),
                );
            }
            mb.body(MimePart::new("multipart/mixed", parts))
        }
    } else {
        // Plain-text mode. Callers strip inline parts in plain-text mode (matching Gmail
        // web), so only regular attachments should reach here. If any inline parts do
        // arrive, they are treated as regular attachments (defense-in-depth).
        attachments.iter().fold(mb.text_body(body_str), |mb, att| {
            mb.attachment(&att.content_type, &att.filename, att.data.as_slice())
        })
    };

    mb.write_to_string()
        .map_err(|e| GwsError::Other(anyhow::anyhow!("Failed to serialize email: {e}")))
}

/// Strip HTML tags from a string, inserting newlines for block-level elements.
///
/// Intended for generating a plain-text fallback from an HTML email body.
/// Handles common HTML entities. Does not parse malformed nesting.
fn strip_html_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut chars = html.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '<' {
            let mut tag = String::new();
            for c in chars.by_ref() {
                if c == '>' {
                    break;
                }
                tag.push(c);
            }
            let t = tag.trim().to_ascii_lowercase();
            if t.starts_with("br")
                || matches!(
                    t.as_str(),
                    "/p" | "/div"
                        | "/li"
                        | "/tr"
                        | "/h1"
                        | "/h2"
                        | "/h3"
                        | "/h4"
                        | "/h5"
                        | "/h6"
                        | "/blockquote"
                )
            {
                out.push('\n');
            }
        } else {
            out.push(ch);
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

/// Parse an optional clap argument, trimming whitespace and treating
/// empty/whitespace-only values as None.
pub(super) fn parse_optional_trimmed(matches: &ArgMatches, name: &str) -> Option<String> {
    matches
        .get_one::<String>(name)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parse an optional clap argument as a comma-separated mailbox list.
/// Returns `None` when the argument is absent, empty, or yields no valid addresses.
pub(super) fn parse_optional_mailboxes(matches: &ArgMatches, name: &str) -> Option<Vec<Mailbox>> {
    parse_optional_trimmed(matches, name)
        .map(|s| Mailbox::parse_list(&s))
        .filter(|v| !v.is_empty())
}

/// Gmail API upload endpoint limit is 35MB (per discovery document). Messages are
/// sent as multipart/related with the raw RFC 5322 message as the media part, so
/// the limit applies to the entire MIME message including headers, body, and
/// base64-encoded attachments. 25MB raw attachments ≈ 33MB with base64 + overhead.
const MAX_TOTAL_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

/// A file attachment ready to add to an outgoing message.
///
/// Created either from a local file (`--attach`, where `content_type` is
/// inferred from the extension via `mime_guess2`) or from an original
/// message's MIME part (`fetch_original_parts`, where `content_type` comes
/// from the Gmail API). mail-builder handles RFC 2231 encoding for non-ASCII
/// filenames in the Content-Disposition header.
#[derive(Debug)]
pub(crate) struct Attachment {
    pub filename: String,
    pub content_type: String,
    pub data: Vec<u8>,
    /// When present, this part is an inline image. Used by `finalize_message` to
    /// place the part inside a `multipart/related` container with `.inline().cid()`.
    pub content_id: Option<String>,
}

impl Attachment {
    /// Whether this attachment is an inline image (has a Content-ID) vs a regular file.
    pub fn is_inline(&self) -> bool {
        self.content_id.is_some()
    }
}

/// Read and validate attachments from `--attach` arguments.
///
/// Rejects control characters in paths, non-regular files, empty files,
/// and total size exceeding `MAX_TOTAL_ATTACHMENT_BYTES`.
///
/// Absolute and relative paths are both allowed. Unlike `--output-dir` (where
/// write confinement matters), `--attach` only reads files the user's process
/// already has access to. Path traversal restrictions would not prevent data
/// exfiltration — an agent could read any file via other means (e.g., shell
/// commands). The real mitigation for agent misuse is `--dry-run` and human
/// review of the command before execution.
pub(super) fn parse_attachments(matches: &ArgMatches) -> Result<Vec<Attachment>, GwsError> {
    let paths: Vec<&String> = matches
        .get_many::<String>("attach")
        .map(|v| v.collect())
        .unwrap_or_default();

    let mut attachments = Vec::with_capacity(paths.len());
    let mut total_bytes: u64 = 0;

    for path in paths {
        let canonical = crate::validate::validate_safe_file_path(path, "--attach")?;

        let metadata = std::fs::metadata(&canonical)
            .map_err(|e| GwsError::Validation(format!("Cannot read --attach '{path}': {e}")))?;
        if !metadata.is_file() {
            return Err(GwsError::Validation(format!(
                "--attach '{path}' is not a regular file"
            )));
        }

        let data = std::fs::read(&canonical)
            .map_err(|e| GwsError::Validation(format!("Cannot read --attach '{path}': {e}")))?;
        if data.is_empty() {
            return Err(GwsError::Validation(format!(
                "--attach '{path}' is empty (0 bytes)"
            )));
        }
        // Size check uses actual bytes read, not metadata, to avoid TOCTOU race
        total_bytes += data.len() as u64;
        if total_bytes > MAX_TOTAL_ATTACHMENT_BYTES {
            return Err(GwsError::Validation(format!(
                "Total attachment size exceeds {}MB limit",
                MAX_TOTAL_ATTACHMENT_BYTES / (1024 * 1024)
            )));
        }
        // file_name() is None for paths like "/", "..", or "." — already caught by is_file().
        // to_str() is None only for non-UTF-8 filenames — impossible since path is &String.
        let filename = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                GwsError::Validation(format!("--attach '{path}': could not extract filename"))
            })?;
        let content_type = mime_guess2::from_path(&canonical)
            .first_or_octet_stream()
            .to_string();

        attachments.push(Attachment {
            filename: filename.to_string(),
            content_type,
            data,
            content_id: None,
        });
    }

    Ok(attachments)
}

fn resolve_send_method(
    doc: &crate::discovery::RestDescription,
) -> Result<&crate::discovery::RestMethod, GwsError> {
    let users_res = doc
        .resources
        .get("users")
        .ok_or_else(|| GwsError::Discovery("Resource 'users' not found".to_string()))?;
    let messages_res = users_res
        .resources
        .get("messages")
        .ok_or_else(|| GwsError::Discovery("Resource 'users.messages' not found".to_string()))?;
    messages_res
        .methods
        .get("send")
        .ok_or_else(|| GwsError::Discovery("Method 'users.messages.send' not found".to_string()))
}

fn resolve_draft_method(
    doc: &crate::discovery::RestDescription,
) -> Result<&crate::discovery::RestMethod, GwsError> {
    let users_res = doc
        .resources
        .get("users")
        .ok_or_else(|| GwsError::Discovery("Resource 'users' not found".to_string()))?;
    let drafts_res = users_res
        .resources
        .get("drafts")
        .ok_or_else(|| GwsError::Discovery("Resource 'users.drafts' not found".to_string()))?;
    drafts_res
        .methods
        .get("create")
        .ok_or_else(|| GwsError::Discovery("Method 'users.drafts.create' not found".to_string()))
}

/// Resolve either `users.drafts.create` or `users.messages.send` based on the draft flag.
pub(crate) fn resolve_mail_method(
    doc: &crate::discovery::RestDescription,
    draft: bool,
) -> Result<&crate::discovery::RestMethod, GwsError> {
    if draft {
        resolve_draft_method(doc)
    } else {
        resolve_send_method(doc)
    }
}

/// Build the JSON metadata for the upload endpoint.
///
/// For `users.messages.send`: `{"threadId": "..."}` (only when replying/forwarding);
/// returns `None` for new messages.
/// For `users.drafts.create`: `{"message": {"threadId": "..."}}` when replying/forwarding,
/// or `{"message": {}}` for a new draft (wrapper is always required).
fn build_send_metadata(thread_id: Option<&str>, draft: bool) -> Option<String> {
    if draft {
        let message = match thread_id {
            Some(id) => json!({ "message": { "threadId": id } }),
            None => json!({ "message": {} }),
        };
        Some(message.to_string())
    } else {
        thread_id.map(|id| json!({ "threadId": id }).to_string())
    }
}

pub(super) async fn dispatch_raw_email(
    doc: &crate::discovery::RestDescription,
    matches: &ArgMatches,
    raw_message: &str,
    thread_id: Option<&str>,
    existing_token: Option<&str>,
) -> Result<(), GwsError> {
    let draft = matches.get_flag("draft");
    let metadata = build_send_metadata(thread_id, draft);
    let method = resolve_mail_method(doc, draft)?;
    let params = json!({ "userId": "me" });
    let params_str = params.to_string();

    let (token, auth_method) = match existing_token {
        Some(t) => (Some(t.to_string()), executor::AuthMethod::OAuth),
        None => {
            let scopes: Vec<&str> = method.scopes.iter().map(|s| s.as_str()).collect();
            match auth::get_token(&scopes).await {
                Ok(t) => (Some(t), executor::AuthMethod::OAuth),
                Err(e) if matches.get_flag("dry-run") => {
                    eprintln!("Note: auth skipped for dry-run ({e})");
                    (None, executor::AuthMethod::None)
                }
                Err(e) => return Err(GwsError::Auth(format!("Gmail auth failed: {e}"))),
            }
        }
    };

    let pagination = executor::PaginationConfig {
        page_all: false,
        page_limit: 10,
        page_delay_ms: 100,
    };

    executor::execute_method(
        doc,
        method,
        Some(&params_str),
        metadata.as_deref(),
        token.as_deref(),
        auth_method,
        None,
        Some(executor::UploadSource::Bytes {
            data: raw_message.as_bytes(),
            content_type: "message/rfc822",
        }),
        matches.get_flag("dry-run"),
        &pagination,
        None,
        &crate::helpers::modelarmor::SanitizeMode::Warn,
        &crate::formatter::OutputFormat::default(),
        false,
    )
    .await?;

    if draft && !matches.get_flag("dry-run") {
        eprintln!("Tip: copy the draft \"id\" from the response above, then send with:");
        eprintln!("  gws gmail users.drafts.send --body '{{\"id\":\"<draft-id>\"}}'");
    }

    Ok(())
}

/// Add common arguments shared by all mail subcommands (--attach, --cc, --bcc, --html, --dry-run, --draft).
fn common_mail_args(cmd: Command) -> Command {
    cmd.arg(
        Arg::new("attach")
            .short('a')
            .long("attach")
            .help("Attach a file (can be specified multiple times)")
            .action(ArgAction::Append)
            .value_name("PATH"),
    )
    .arg(
        Arg::new("cc")
            .long("cc")
            .help("CC email address(es), comma-separated")
            .value_name("EMAILS"),
    )
    .arg(
        Arg::new("bcc")
            .long("bcc")
            .help("BCC email address(es), comma-separated")
            .value_name("EMAILS"),
    )
    .arg(
        Arg::new("html")
            .long("html")
            .help("Treat --body as HTML content (default is plain text)")
            .action(ArgAction::SetTrue),
    )
    .arg(
        Arg::new("dry-run")
            .long("dry-run")
            .help("Show the request that would be sent without executing it")
            .action(ArgAction::SetTrue),
    )
    .arg(
        Arg::new("draft")
            .long("draft")
            .help("Save as draft instead of sending")
            .action(ArgAction::SetTrue),
    )
}

/// Add arguments shared by +reply and +reply-all (everything except --remove).
fn common_reply_args(cmd: Command) -> Command {
    common_mail_args(
        cmd.arg(
            Arg::new("message-id")
                .long("message-id")
                .help("Gmail message ID to reply to")
                .required(true)
                .value_name("ID"),
        )
        .arg(
            Arg::new("body")
                .long("body")
                .help("Reply body (plain text, or HTML with --html)")
                .required(true)
                .value_name("TEXT"),
        )
        .arg(
            Arg::new("from")
                .long("from")
                .help("Sender address (for send-as/alias; omit to use account default)")
                .value_name("EMAIL"),
        )
        .arg(
            Arg::new("to")
                .long("to")
                .help("Additional To email address(es), comma-separated")
                .value_name("EMAILS"),
        ),
    )
}

impl Helper for GmailHelper {
    /// Register all Gmail helper subcommands (`+send`, `+reply`, `+reply-all`,
    /// `+forward`, `+triage`, `+watch`) with their arguments and help text.
    fn inject_commands(
        &self,
        mut cmd: Command,
        _doc: &crate::discovery::RestDescription,
    ) -> Command {
        cmd = cmd.subcommand(
            common_mail_args(
                Command::new("+send")
                    .about("[Helper] Send an email")
                    .arg(
                        Arg::new("to")
                            .long("to")
                            .help("Recipient email address(es), comma-separated")
                            .required(true)
                            .value_name("EMAILS"),
                    )
                    .arg(
                        Arg::new("subject")
                            .long("subject")
                            .help("Email subject")
                            .required(true)
                            .value_name("SUBJECT"),
                    )
                    .arg(
                        Arg::new("body")
                            .long("body")
                            .help("Email body (plain text, or HTML with --html)")
                            .required(true)
                            .value_name("TEXT"),
                    )
                    .arg(
                        Arg::new("from")
                            .long("from")
                            .help("Sender address (for send-as/alias; omit to use account default)")
                            .value_name("EMAIL"),
                    ),
            )
            .after_help(
                "\
EXAMPLES:
  gws gmail +send --to alice@example.com --subject 'Hello' --body 'Hi Alice!'
  gws gmail +send --to alice@example.com --subject 'Hello' --body 'Hi!' --cc bob@example.com
  gws gmail +send --to alice@example.com --subject 'Hello' --body '<b>Bold</b> text' --html
  gws gmail +send --to alice@example.com --subject 'Hello' --body 'Hi!' --from alias@example.com
  gws gmail +send --to alice@example.com --subject 'Report' --body 'See attached' -a report.pdf
  gws gmail +send --to alice@example.com --subject 'Files' --body 'Two files' -a a.pdf -a b.csv
  gws gmail +send --to alice@example.com --subject 'Hello' --body 'Hi!' --draft

TIPS:
  Handles RFC 5322 formatting, MIME encoding, and base64 automatically.
  Use --from to send from a configured send-as alias instead of your primary address.
  Use -a/--attach to add file attachments. Can be specified multiple times. Total size limit: 25MB.
  With --html, use fragment tags (<p>, <b>, <a>, <br>, etc.) — no <html>/<body> wrapper needed.
  Use --draft to save the message as a draft instead of sending it immediately.",
            ),
        );

        cmd = cmd.subcommand(
            Command::new("+triage")
                .about("[Helper] Show unread inbox summary (sender, subject, date)")
                .arg(
                    Arg::new("max")
                        .long("max")
                        .help("Maximum messages to show (default: 20)")
                        .default_value("20")
                        .value_name("N"),
                )
                .arg(
                    Arg::new("query")
                        .long("query")
                        .help("Gmail search query (default: is:unread)")
                        .value_name("QUERY"),
                )
                .arg(
                    Arg::new("labels")
                        .long("labels")
                        .help("Include label names in output")
                        .action(ArgAction::SetTrue),
                )
                .after_help(
                    "\
EXAMPLES:
  gws gmail +triage
  gws gmail +triage --max 5 --query 'from:boss'
  gws gmail +triage --format json | jq '.[].subject'
  gws gmail +triage --labels

TIPS:
  Read-only — never modifies your mailbox.
  Defaults to table output format.",
                ),
        );

        cmd = cmd.subcommand(
            common_reply_args(
                Command::new("+reply")
                    .about("[Helper] Reply to a message (handles threading automatically)"),
            )
            .after_help(
                "\
EXAMPLES:
  gws gmail +reply --message-id 18f1a2b3c4d --body 'Thanks, got it!'
  gws gmail +reply --message-id 18f1a2b3c4d --body 'Looping in Carol' --cc carol@example.com
  gws gmail +reply --message-id 18f1a2b3c4d --body 'Adding Dave' --to dave@example.com
  gws gmail +reply --message-id 18f1a2b3c4d --body '<b>Bold reply</b>' --html
  gws gmail +reply --message-id 18f1a2b3c4d --body 'Updated version' -a updated.docx
  gws gmail +reply --message-id 18f1a2b3c4d --body 'Draft reply' --draft

TIPS:
  Automatically sets In-Reply-To, References, and threadId headers.
  Quotes the original message in the reply body.
  --to adds extra recipients to the To field.
  Use -a/--attach to add file attachments. Can be specified multiple times.
  With --html, the quoted block uses Gmail's gmail_quote CSS classes and preserves HTML formatting. \
Use fragment tags (<p>, <b>, <a>, etc.) — no <html>/<body> wrapper needed.
  With --html, inline images in the quoted message are preserved via cid: references.
  Use --draft to save the reply as a draft instead of sending it immediately.
  For reply-all, use +reply-all instead.",
            ),
        );

        cmd = cmd.subcommand(
            common_reply_args(
                Command::new("+reply-all")
                    .about("[Helper] Reply-all to a message (handles threading automatically)"),
            )
            .arg(
                Arg::new("remove")
                    .long("remove")
                    .help("Exclude recipients from the outgoing reply (comma-separated emails)")
                    .value_name("EMAILS"),
            )
            .after_help(
                    "\
EXAMPLES:
  gws gmail +reply-all --message-id 18f1a2b3c4d --body 'Sounds good to me!'
  gws gmail +reply-all --message-id 18f1a2b3c4d --body 'Updated' --remove bob@example.com
  gws gmail +reply-all --message-id 18f1a2b3c4d --body 'Adding Eve' --cc eve@example.com
  gws gmail +reply-all --message-id 18f1a2b3c4d --body '<i>Noted</i>' --html
  gws gmail +reply-all --message-id 18f1a2b3c4d --body 'Notes attached' -a notes.pdf
  gws gmail +reply-all --message-id 18f1a2b3c4d --body 'Draft reply' --draft

TIPS:
  Replies to the sender and all original To/CC recipients.
  Use --to to add extra recipients to the To field.
  Use --cc to add new CC recipients.
  Use --bcc for recipients who should not be visible to others.
  Use --remove to exclude recipients from the outgoing reply, including the sender or Reply-To target.
  The command fails if no To recipient remains after exclusions and --to additions.
  Use -a/--attach to add file attachments. Can be specified multiple times.
  With --html, the quoted block uses Gmail's gmail_quote CSS classes and preserves HTML formatting. \
Use fragment tags (<p>, <b>, <a>, etc.) — no <html>/<body> wrapper needed.
  With --html, inline images in the quoted message are preserved via cid: references.
  Use --draft to save the reply as a draft instead of sending it immediately.",
                ),
        );

        cmd = cmd.subcommand(
            common_mail_args(
                Command::new("+forward")
                    .about("[Helper] Forward a message to new recipients")
                    .arg(
                        Arg::new("message-id")
                            .long("message-id")
                            .help("Gmail message ID to forward")
                            .required(true)
                            .value_name("ID"),
                    )
                    .arg(
                        Arg::new("to")
                            .long("to")
                            .help("Recipient email address(es), comma-separated")
                            .required(true)
                            .value_name("EMAILS"),
                    )
                    .arg(
                        Arg::new("from")
                            .long("from")
                            .help("Sender address (for send-as/alias; omit to use account default)")
                            .value_name("EMAIL"),
                    )
                    .arg(
                        Arg::new("body")
                            .long("body")
                            .help("Optional note to include above the forwarded message (plain text, or HTML with --html)")
                            .value_name("TEXT"),
                    )
                    .arg(
                        Arg::new("no-original-attachments")
                            .long("no-original-attachments")
                            .help("Do not include file attachments from the original message (inline images in --html mode are preserved)")
                            .action(ArgAction::SetTrue),
                    ),
            )
            .after_help(
                    "\
EXAMPLES:
  gws gmail +forward --message-id 18f1a2b3c4d --to dave@example.com
  gws gmail +forward --message-id 18f1a2b3c4d --to dave@example.com --body 'FYI see below'
  gws gmail +forward --message-id 18f1a2b3c4d --to dave@example.com --cc eve@example.com
  gws gmail +forward --message-id 18f1a2b3c4d --to dave@example.com --body '<p>FYI</p>' --html
  gws gmail +forward --message-id 18f1a2b3c4d --to dave@example.com -a notes.pdf
  gws gmail +forward --message-id 18f1a2b3c4d --to dave@example.com --no-original-attachments
  gws gmail +forward --message-id 18f1a2b3c4d --to dave@example.com --draft

TIPS:
  Includes the original message with sender, date, subject, and recipients.
  Original attachments are included by default (matching Gmail web behavior).
  With --html, inline images are also preserved via cid: references.
  In plain-text mode, inline images are not included (matching Gmail web).
  Use --no-original-attachments to forward without the original message's files.
  Use -a/--attach to add extra file attachments. Can be specified multiple times.
  Combined size of original and user attachments is limited to 25MB.
  With --html, the forwarded block uses Gmail's gmail_quote CSS classes and preserves HTML formatting. \
Use fragment tags (<p>, <b>, <a>, etc.) — no <html>/<body> wrapper needed.
  Use --draft to save the forward as a draft instead of sending it immediately.",
                ),
        );

        cmd = cmd.subcommand(
            Command::new("+read")
                .about("[Helper] Read a message and extract its body or headers")
                .arg(
                    Arg::new("id")
                        .long("id")
                        .alias("message-id")
                        .required(true)
                        .help("The Gmail message ID to read")
                        .value_name("ID"),
                )
                .arg(
                    Arg::new("headers")
                        .long("headers")
                        .help("Include headers (From, To, Subject, Date) in the output")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("format")
                        .long("format")
                        .help("Output format (text, json)")
                        .value_parser(["text", "json"])
                        .default_value("text"),
                )
                .arg(
                    Arg::new("html")
                        .long("html")
                        .help("Return HTML body instead of plain text")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("dry-run")
                        .long("dry-run")
                        .help("Show the request that would be sent without executing it")
                        .action(ArgAction::SetTrue),
                )
                .after_help(
                    "\
EXAMPLES:
  gws gmail +read --id 18f1a2b3c4d
  gws gmail +read --id 18f1a2b3c4d --headers
  gws gmail +read --id 18f1a2b3c4d --format json | jq '.body'

TIPS:
  Converts HTML-only messages to plain text automatically.
  Handles multipart/alternative and base64 decoding.",
                ),
        );

        cmd = cmd.subcommand(
            Command::new("+watch")
                .about("[Helper] Watch for new emails and stream them as NDJSON")
                .arg(
                    Arg::new("project")
                        .long("project")
                        .help("GCP project ID for Pub/Sub resources")
                        .value_name("PROJECT"),
                )
                .arg(
                    Arg::new("subscription")
                        .long("subscription")
                        .help("Existing Pub/Sub subscription name (skip setup)")
                        .value_name("NAME"),
                )
                .arg(
                    Arg::new("topic")
                        .long("topic")
                        .help("Existing Pub/Sub topic with Gmail push permission already granted")
                        .value_name("TOPIC"),
                )
                .arg(
                    Arg::new("label-ids")
                        .long("label-ids")
                        .help("Comma-separated Gmail label IDs to filter (e.g., INBOX,UNREAD)")
                        .value_name("LABELS"),
                )
                .arg(
                    Arg::new("max-messages")
                        .long("max-messages")
                        .help("Max messages per pull batch")
                        .value_name("N")
                        .default_value("10"),
                )
                .arg(
                    Arg::new("poll-interval")
                        .long("poll-interval")
                        .help("Seconds between pulls")
                        .value_name("SECS")
                        .default_value("5"),
                )
                .arg(
                    Arg::new("msg-format")
                        .long("msg-format")
                        .help("Gmail message format: full, metadata, minimal, raw")
                        .value_name("FORMAT")
                        .value_parser(["full", "metadata", "minimal", "raw"])
                        .default_value("full"),
                )
                .arg(
                    Arg::new("once")
                        .long("once")
                        .help("Pull once and exit")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("cleanup")
                        .long("cleanup")
                        .help("Delete created Pub/Sub resources on exit")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("output-dir")
                        .long("output-dir")
                        .help("Write each message to a separate JSON file in this directory")
                        .value_name("DIR"),
                )
                .after_help(
                    "\
EXAMPLES:
  gws gmail +watch --project my-gcp-project
  gws gmail +watch --project my-project --label-ids INBOX --once
  gws gmail +watch --subscription projects/p/subscriptions/my-sub
  gws gmail +watch --project my-project --cleanup --output-dir ./emails

TIPS:
  Gmail watch expires after 7 days — re-run to renew.
  Without --cleanup, Pub/Sub resources persist for reconnection.
  Press Ctrl-C to stop gracefully.",
                ),
        );

        cmd
    }

    fn handle<'a>(
        &'a self,
        doc: &'a crate::discovery::RestDescription,
        matches: &'a ArgMatches,
        sanitize_config: &'a crate::helpers::modelarmor::SanitizeConfig,
    ) -> Pin<Box<dyn Future<Output = Result<bool, GwsError>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(matches) = matches.subcommand_matches("+send") {
                handle_send(doc, matches).await?;
                return Ok(true);
            }

            if let Some(matches) = matches.subcommand_matches("+reply") {
                handle_reply(doc, matches, false).await?;
                return Ok(true);
            }

            if let Some(matches) = matches.subcommand_matches("+reply-all") {
                handle_reply(doc, matches, true).await?;
                return Ok(true);
            }

            if let Some(matches) = matches.subcommand_matches("+forward") {
                handle_forward(doc, matches).await?;
                return Ok(true);
            }

            if let Some(matches) = matches.subcommand_matches("+triage") {
                handle_triage(matches).await?;
                return Ok(true);
            }

            if let Some(matches) = matches.subcommand_matches("+read") {
                handle_read(doc, matches).await?;
                return Ok(true);
            }

            if let Some(matches) = matches.subcommand_matches("+watch") {
                handle_watch(matches, sanitize_config).await?;
                return Ok(true);
            }

            Ok(false)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Test-only wrapper: extract the plain text body from a payload using the single-pass walker.
    fn extract_plain_text_body(payload: &Value) -> Option<String> {
        extract_payload_contents(payload).body_text
    }

    /// Test-only wrapper: extract the HTML body from a payload using the single-pass walker.
    fn extract_html_body(payload: &Value) -> Option<String> {
        extract_payload_contents(payload).body_html
    }

    // --- Shared test helpers ---

    /// Extract a header value from raw RFC 5322 output, handling folded lines.
    /// Only searches the header block (before the first blank line).
    pub(super) fn extract_header(raw: &str, name: &str) -> Option<String> {
        let prefix = format!("{}:", name);
        let mut result: Option<String> = None;
        let mut collecting = false;
        for line in raw.lines() {
            // Blank line = end of headers per RFC 5322
            if line.is_empty() || line == "\r" {
                break;
            }
            if line.len() >= prefix.len() && line[..prefix.len()].eq_ignore_ascii_case(&prefix) {
                result = Some(line[prefix.len()..].trim().to_string());
                collecting = true;
            } else if collecting && (line.starts_with(' ') || line.starts_with('\t')) {
                if let Some(ref mut r) = result {
                    r.push(' ');
                    r.push_str(line.trim());
                }
            } else {
                collecting = false;
            }
        }
        result
    }

    /// Strip quoted-printable soft line breaks from raw output.
    pub(super) fn strip_qp_soft_breaks(raw: &str) -> String {
        raw.replace("=\r\n", "").replace("=\n", "")
    }

    // --- mail-builder integration tests ---

    #[test]
    fn test_to_mb_address_bare_email() {
        let mailbox = Mailbox::parse("alice@example.com");
        let mut mb = mail_builder::MessageBuilder::new();
        mb = mb
            .to(to_mb_address(&mailbox))
            .subject("test")
            .text_body("body");
        let raw = mb.write_to_string().unwrap();
        let to = extract_header(&raw, "To").unwrap();
        assert!(to.contains("alice@example.com"));
    }

    #[test]
    fn test_to_mb_address_with_display_name() {
        let mailbox = Mailbox::parse("Alice Smith <alice@example.com>");
        let mut mb = mail_builder::MessageBuilder::new();
        mb = mb
            .to(to_mb_address(&mailbox))
            .subject("test")
            .text_body("body");
        let raw = mb.write_to_string().unwrap();
        let to = extract_header(&raw, "To").unwrap();
        assert!(to.contains("alice@example.com"));
        assert!(to.contains("Alice Smith"));
    }

    #[test]
    fn test_to_mb_address_list_multiple() {
        let mailboxes = Mailbox::parse_list("alice@example.com, Bob <bob@example.com>");
        let mut mb = mail_builder::MessageBuilder::new();
        mb = mb
            .to(to_mb_address_list(&mailboxes))
            .subject("test")
            .text_body("body");
        let raw = mb.write_to_string().unwrap();
        let to = extract_header(&raw, "To").unwrap();
        assert!(to.contains("alice@example.com"));
        assert!(to.contains("bob@example.com"));
        assert!(to.contains("Bob"));
    }

    #[test]
    fn test_set_threading_headers_output() {
        let refs = vec![
            "ref-1@example.com".to_string(),
            "ref-2@example.com".to_string(),
        ];
        let threading = ThreadingHeaders {
            in_reply_to: "reply-to@example.com",
            references: &refs,
        };
        let mb = mail_builder::MessageBuilder::new();
        let mb = mb
            .to(MbAddress::new_address(None::<&str>, "test@example.com"))
            .subject("test")
            .text_body("body");
        let mb = set_threading_headers(mb, &threading);
        let raw = mb.write_to_string().unwrap();

        let in_reply_to = extract_header(&raw, "In-Reply-To").unwrap();
        assert!(in_reply_to.contains("reply-to@example.com"));

        let references = extract_header(&raw, "References").unwrap();
        assert!(references.contains("ref-1@example.com"));
        assert!(references.contains("ref-2@example.com"));
    }

    // --- OriginalMessage tests ---

    #[test]
    fn test_original_message_default() {
        let d = OriginalMessage::default();
        assert!(d.thread_id.is_none());
        assert!(d.message_id.is_empty());
        assert!(d.references.is_empty());
        assert!(d.from.email.is_empty());
        assert!(d.from.name.is_none());
        assert!(d.reply_to.is_none());
        assert!(d.to.is_empty());
        assert!(d.cc.is_none());
        assert!(d.subject.is_empty());
        assert!(d.date.is_none());
        assert!(d.body_text.is_empty());
        assert!(d.body_html.is_none());
        assert!(d.parts.is_empty());
    }

    #[test]
    fn test_parse_original_message_minimal() {
        let msg = json!({
            "threadId": "t1",
            "snippet": "fallback text",
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    { "name": "From", "value": "alice@example.com" },
                    { "name": "Subject", "value": "Hi" },
                    { "name": "Message-ID", "value": "<min@example.com>" }
                ],
                "body": {
                    "data": URL_SAFE.encode("Hello")
                }
            }
        });
        let original = parse_original_message(&msg).unwrap();
        assert_eq!(original.thread_id.as_deref(), Some("t1"));
        assert_eq!(original.from.email, "alice@example.com");
        assert_eq!(original.subject, "Hi");
        assert_eq!(original.body_text, "Hello");
        assert_eq!(original.message_id, "min@example.com");
        // Missing optional fields default to None/empty
        assert!(original.reply_to.is_none());
        assert!(original.cc.is_none());
        assert!(original.date.is_none());
        assert!(original.references.is_empty());
        assert!(original.body_html.is_none());
    }

    #[test]
    fn test_parse_original_message_bare_message_id() {
        let msg = json!({
            "threadId": "t1",
            "snippet": "",
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    { "name": "From", "value": "alice@example.com" },
                    { "name": "Subject", "value": "Hi" },
                    { "name": "Message-ID", "value": "bare-id@example.com" }
                ],
                "body": { "data": URL_SAFE.encode("text") }
            }
        });
        let original = parse_original_message(&msg).unwrap();
        // Bare ID (no angle brackets) should be preserved as-is
        assert_eq!(original.message_id, "bare-id@example.com");
    }

    #[test]
    fn test_parse_original_message_missing_payload() {
        let msg = json!({
            "threadId": "t1",
            "snippet": "fallback"
        });
        // Missing payload means no From or Message-ID → error
        let result = parse_original_message(&msg);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_original_message_missing_thread_id() {
        let msg = json!({
            "snippet": "text",
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    { "name": "From", "value": "alice@example.com" },
                    { "name": "Message-ID", "value": "<msg@example.com>" }
                ],
                "body": { "data": URL_SAFE.encode("Hello") }
            }
        });
        let result = parse_original_message(&msg).unwrap();
        assert!(result.thread_id.is_none());
    }

    #[test]
    fn test_parse_original_message_missing_from() {
        let msg = json!({
            "threadId": "t1",
            "snippet": "text",
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    { "name": "Message-ID", "value": "<msg@example.com>" }
                ],
                "body": { "data": URL_SAFE.encode("Hello") }
            }
        });
        let result = parse_original_message(&msg);
        assert!(result.is_err());
        assert!(result.err().unwrap().to_string().contains("From"));
    }

    #[test]
    fn test_parse_original_message_missing_message_id() {
        let msg = json!({
            "threadId": "t1",
            "snippet": "text",
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    { "name": "From", "value": "alice@example.com" }
                ],
                "body": { "data": URL_SAFE.encode("Hello") }
            }
        });
        let result = parse_original_message(&msg);
        assert!(result.is_err());
        assert!(result.err().unwrap().to_string().contains("Message-ID"));
    }

    #[test]
    fn test_parse_original_message_snippet_fallback() {
        // When only text/html is present (no text/plain), body_text falls back to snippet
        let msg = json!({
            "threadId": "t1",
            "snippet": "Snippet fallback text",
            "payload": {
                "mimeType": "text/html",
                "headers": [
                    { "name": "From", "value": "alice@example.com" },
                    { "name": "Message-ID", "value": "<msg@example.com>" }
                ],
                "body": { "data": URL_SAFE.encode("<p>HTML only</p>") }
            }
        });
        let original = parse_original_message(&msg).unwrap();
        assert_eq!(original.body_text, "Snippet fallback text");
        assert_eq!(original.body_html.unwrap(), "<p>HTML only</p>");
    }

    // --- extract_plain_text_body tests ---

    #[test]
    fn test_extract_plain_text_body_simple() {
        let payload = json!({
            "mimeType": "text/plain",
            "body": {
                "data": URL_SAFE.encode("Hello, world!")
            }
        });
        assert_eq!(extract_plain_text_body(&payload).unwrap(), "Hello, world!");
    }

    #[test]
    fn test_extract_plain_text_body_multipart() {
        let payload = json!({
            "mimeType": "multipart/alternative",
            "parts": [
                {
                    "mimeType": "text/plain",
                    "body": { "data": URL_SAFE.encode("Plain text body") }
                },
                {
                    "mimeType": "text/html",
                    "body": { "data": URL_SAFE.encode("<p>HTML body</p>") }
                }
            ]
        });
        assert_eq!(
            extract_plain_text_body(&payload).unwrap(),
            "Plain text body"
        );
    }

    #[test]
    fn test_extract_plain_text_body_nested_multipart() {
        let payload = json!({
            "mimeType": "multipart/mixed",
            "parts": [
                {
                    "mimeType": "multipart/alternative",
                    "parts": [
                        {
                            "mimeType": "text/plain",
                            "body": { "data": URL_SAFE.encode("Nested plain text") }
                        },
                        {
                            "mimeType": "text/html",
                            "body": { "data": URL_SAFE.encode("<p>HTML</p>") }
                        }
                    ]
                },
                {
                    "mimeType": "application/pdf",
                    "body": { "attachmentId": "att123" }
                }
            ]
        });
        assert_eq!(
            extract_plain_text_body(&payload).unwrap(),
            "Nested plain text"
        );
    }

    #[test]
    fn test_extract_plain_text_body_no_text_part() {
        let payload = json!({
            "mimeType": "text/html",
            "body": { "data": URL_SAFE.encode("<p>Only HTML</p>") }
        });
        assert!(extract_plain_text_body(&payload).is_none());
    }

    fn sample_original() -> OriginalMessage {
        OriginalMessage {
            thread_id: Some("thread-1".to_string()),
            message_id: "<msg@example.com>".to_string(),
            from: Mailbox::parse("Alice <alice@example.com>"),
            to: Mailbox::parse_list("bob@example.com, Carol <carol@example.com>"),
            cc: Some(Mailbox::parse_list("dave@example.com")),
            subject: "Re: test".to_string(),
            date: Some("Thu, 1 Jan 2026 00:00:00 +0000".to_string()),
            body_text: "plain body".to_string(),
            body_html: Some("<p>html body</p>".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn test_build_read_result_text_with_headers() {
        let result = build_read_result(&sample_original(), Some("plain body"), "s", false, true);
        assert_eq!(result["message_id"], "<msg@example.com>");
        assert_eq!(result["thread_id"], "thread-1");
        assert_eq!(result["subject"], "Re: test");
        assert_eq!(result["date"], "Thu, 1 Jan 2026 00:00:00 +0000");
        assert_eq!(result["body"], "plain body");
        // From is a single string; To/Cc are arrays.
        assert!(result["from"]
            .as_str()
            .unwrap()
            .contains("alice@example.com"));
        let to = result["to"].as_array().unwrap();
        assert_eq!(to.len(), 2);
        assert!(to[1].as_str().unwrap().contains("carol@example.com"));
        let cc = result["cc"].as_array().unwrap();
        assert_eq!(cc.len(), 1);
        assert!(cc[0].as_str().unwrap().contains("dave@example.com"));
    }

    #[test]
    fn test_build_read_result_html_body() {
        let result = build_read_result(&sample_original(), Some("plain body"), "s", true, false);
        assert_eq!(result["body"], "<p>html body</p>");
    }

    #[test]
    fn test_build_read_result_html_falls_back_to_text_when_empty() {
        let mut original = sample_original();
        original.body_html = Some("   ".to_string()); // whitespace-only HTML
        let result = build_read_result(&original, Some("plain body"), "s", true, false);
        assert_eq!(result["body"], "plain body");
    }

    #[test]
    fn test_build_read_result_omits_headers_when_disabled() {
        let result = build_read_result(&sample_original(), Some("plain body"), "s", false, false);
        // Body and identifiers are always present; headers are omitted.
        assert_eq!(result["body"], "plain body");
        assert_eq!(result["message_id"], "<msg@example.com>");
        assert!(result.get("from").is_none());
        assert!(result.get("to").is_none());
        assert!(result.get("cc").is_none());
        assert!(result.get("subject").is_none());
    }

    #[test]
    fn test_build_read_result_omits_absent_optional_fields() {
        let original = OriginalMessage {
            message_id: "<m@example.com>".to_string(),
            from: Mailbox::parse("alice@example.com"),
            to: Mailbox::parse_list("bob@example.com"),
            body_text: "b".to_string(),
            ..Default::default()
        };
        let result = build_read_result(&original, Some("b"), "s", false, true);
        // No thread_id, cc, or date on this message → keys absent, not null.
        assert!(result.get("thread_id").is_none());
        assert!(result.get("cc").is_none());
        assert!(result.get("date").is_none());
    }

    #[test]
    fn test_inject_commands() {
        let helper = GmailHelper;
        let cmd = Command::new("test");
        let doc = crate::discovery::RestDescription::default();

        let cmd = helper.inject_commands(cmd, &doc);
        let subcommands: Vec<_> = cmd.get_subcommands().map(|s| s.get_name()).collect();
        assert!(subcommands.contains(&"+watch"));
        assert!(subcommands.contains(&"+send"));
        assert!(subcommands.contains(&"+reply"));
        assert!(subcommands.contains(&"+reply-all"));
        assert!(subcommands.contains(&"+forward"));
        assert!(subcommands.contains(&"+read"));
    }

    #[test]
    fn test_build_send_metadata_with_thread_id() {
        let metadata = build_send_metadata(Some("thread-123"), false).unwrap();
        let parsed: Value = serde_json::from_str(&metadata).unwrap();
        assert_eq!(parsed["threadId"], "thread-123");
    }

    #[test]
    fn test_build_send_metadata_without_thread_id() {
        assert!(build_send_metadata(None, false).is_none());
    }

    #[test]
    fn test_build_send_metadata_draft_with_thread_id() {
        let metadata = build_send_metadata(Some("thread-123"), true).unwrap();
        let parsed: Value = serde_json::from_str(&metadata).unwrap();
        assert_eq!(parsed["message"]["threadId"], "thread-123");
    }

    #[test]
    fn test_build_send_metadata_draft_without_thread_id() {
        let metadata = build_send_metadata(None, true).unwrap();
        let parsed: Value = serde_json::from_str(&metadata).unwrap();
        assert!(parsed["message"].is_object());
        assert!(parsed["message"].get("threadId").is_none());
    }

    #[test]
    fn test_append_address_list_header_value() {
        let mut header_value = String::new();

        append_address_list_header_value(&mut header_value, "alice@example.com");
        append_address_list_header_value(&mut header_value, "bob@example.com");
        append_address_list_header_value(&mut header_value, "");

        assert_eq!(header_value, "alice@example.com, bob@example.com");
    }

    #[test]
    fn test_parse_original_message_concatenates_repeated_address_and_reference_headers() {
        let msg = json!({
            "threadId": "thread-123",
            "snippet": "Snippet fallback",
            "payload": {
                "mimeType": "text/html",
                "headers": [
                    { "name": "From", "value": "alice@example.com" },
                    { "name": "Reply-To", "value": "team@example.com" },
                    { "name": "Reply-To", "value": "owner@example.com" },
                    { "name": "To", "value": "bob@example.com" },
                    { "name": "To", "value": "carol@example.com" },
                    { "name": "Cc", "value": "dave@example.com" },
                    { "name": "Cc", "value": "erin@example.com" },
                    { "name": "Subject", "value": "Hello" },
                    { "name": "Date", "value": "Fri, 6 Mar 2026 12:00:00 +0000" },
                    { "name": "Message-ID", "value": "<msg@example.com>" },
                    { "name": "References", "value": "<ref-1@example.com>" },
                    { "name": "References", "value": "<ref-2@example.com>" }
                ],
                "body": {
                    "data": URL_SAFE.encode("<p>HTML only</p>")
                }
            }
        });

        let original = parse_original_message(&msg).unwrap();

        assert_eq!(original.thread_id.as_deref(), Some("thread-123"));
        assert_eq!(original.from.email, "alice@example.com");
        let reply_to = original.reply_to.unwrap();
        assert_eq!(reply_to.len(), 2);
        assert_eq!(reply_to[0].email, "team@example.com");
        assert_eq!(reply_to[1].email, "owner@example.com");
        assert_eq!(original.to.len(), 2);
        assert_eq!(original.to[0].email, "bob@example.com");
        assert_eq!(original.to[1].email, "carol@example.com");
        let cc = original.cc.unwrap();
        assert_eq!(cc.len(), 2);
        assert_eq!(cc[0].email, "dave@example.com");
        assert_eq!(cc[1].email, "erin@example.com");
        assert_eq!(original.subject, "Hello");
        assert_eq!(
            original.date.as_deref(),
            Some("Fri, 6 Mar 2026 12:00:00 +0000")
        );
        assert_eq!(original.message_id, "msg@example.com");
        assert_eq!(
            original.references,
            vec!["ref-1@example.com", "ref-2@example.com"]
        );
        assert_eq!(original.body_text, "Snippet fallback");
        assert_eq!(original.body_html.as_deref(), Some("<p>HTML only</p>"));
    }

    #[test]
    fn test_parse_original_message_handles_non_canonical_header_casing() {
        // Regression for upstream #642: Exchange/Outlook emit "CC" in uppercase,
        // other MTAs use lowercase. All variants must be recognized.
        let msg = json!({
            "threadId": "thread-1",
            "snippet": "s",
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    { "name": "FROM", "value": "alice@example.com" },
                    { "name": "to", "value": "bob@example.com" },
                    { "name": "CC", "value": "carol@example.com" },
                    { "name": "subject", "value": "Re: test" },
                    { "name": "MESSAGE-ID", "value": "<msg@example.com>" },
                    { "name": "references", "value": "<ref@example.com>" }
                ],
                "body": { "data": URL_SAFE.encode("body") }
            }
        });

        let original = parse_original_message(&msg).unwrap();
        assert_eq!(original.from.email, "alice@example.com");
        assert_eq!(original.to.len(), 1);
        assert_eq!(original.to[0].email, "bob@example.com");
        let cc = original
            .cc
            .expect("CC header should be recognized regardless of casing");
        assert_eq!(cc.len(), 1);
        assert_eq!(cc[0].email, "carol@example.com");
        assert_eq!(original.subject, "Re: test");
        assert_eq!(original.message_id, "msg@example.com");
        assert_eq!(original.references, vec!["ref@example.com"]);
    }

    #[test]
    fn test_parse_original_message_multipart_alternative() {
        let msg = json!({
            "threadId": "thread-456",
            "snippet": "Snippet ignored when text/plain exists",
            "payload": {
                "mimeType": "multipart/alternative",
                "headers": [
                    { "name": "From", "value": "alice@example.com" },
                    { "name": "To", "value": "bob@example.com" },
                    { "name": "Subject", "value": "Hello" },
                    { "name": "Date", "value": "Fri, 6 Mar 2026 12:00:00 +0000" },
                    { "name": "Message-ID", "value": "<msg@example.com>" }
                ],
                "parts": [
                    {
                        "mimeType": "text/plain",
                        "body": { "data": URL_SAFE.encode("Plain text body") }
                    },
                    {
                        "mimeType": "text/html",
                        "body": { "data": URL_SAFE.encode("<p>Rich HTML body</p>") }
                    }
                ]
            }
        });

        let original = parse_original_message(&msg).unwrap();

        assert_eq!(original.body_text, "Plain text body");
        assert_eq!(original.body_html.as_deref(), Some("<p>Rich HTML body</p>"));
    }

    #[test]
    fn test_resolve_send_method_finds_gmail_send_method() {
        let mut doc = crate::discovery::RestDescription::default();
        let send_method = crate::discovery::RestMethod {
            http_method: "POST".to_string(),
            path: "gmail/v1/users/{userId}/messages/send".to_string(),
            ..Default::default()
        };

        let mut messages = crate::discovery::RestResource::default();
        messages.methods.insert("send".to_string(), send_method);

        let mut users = crate::discovery::RestResource::default();
        users.resources.insert("messages".to_string(), messages);

        doc.resources = HashMap::from([("users".to_string(), users)]);

        let resolved = resolve_send_method(&doc).unwrap();

        assert_eq!(resolved.http_method, "POST");
        assert_eq!(resolved.path, "gmail/v1/users/{userId}/messages/send");
    }

    #[test]
    fn test_resolve_draft_method_finds_gmail_drafts_create_method() {
        let mut doc = crate::discovery::RestDescription::default();
        let create_method = crate::discovery::RestMethod {
            http_method: "POST".to_string(),
            path: "gmail/v1/users/{userId}/drafts".to_string(),
            ..Default::default()
        };

        let mut drafts = crate::discovery::RestResource::default();
        drafts.methods.insert("create".to_string(), create_method);

        let mut users = crate::discovery::RestResource::default();
        users.resources.insert("drafts".to_string(), drafts);

        doc.resources = HashMap::from([("users".to_string(), users)]);

        let resolved = resolve_draft_method(&doc).unwrap();

        assert_eq!(resolved.http_method, "POST");
        assert_eq!(resolved.path, "gmail/v1/users/{userId}/drafts");
    }

    #[test]
    fn test_html_escape() {
        assert_eq!(html_escape("Hello World"), "Hello World");
        assert_eq!(
            html_escape("Tom & Jerry <tj@example.com>"),
            "Tom &amp; Jerry &lt;tj@example.com&gt;"
        );
        assert_eq!(
            html_escape("He said \"hello\""),
            "He said &quot;hello&quot;"
        );
        assert_eq!(html_escape("it's"), "it&#39;s");
        assert_eq!(html_escape(""), "");
        assert_eq!(
            html_escape("a & b < c > d \"e\" f'g"),
            "a &amp; b &lt; c &gt; d &quot;e&quot; f&#39;g"
        );
    }

    #[test]
    fn test_extract_html_body_direct() {
        let payload = json!({
            "mimeType": "text/html",
            "body": {
                "data": URL_SAFE.encode("<p>Hello</p>")
            }
        });
        assert_eq!(extract_html_body(&payload).as_deref(), Some("<p>Hello</p>"));
    }

    #[test]
    fn test_extract_html_body_from_multipart() {
        let payload = json!({
            "mimeType": "multipart/alternative",
            "parts": [
                {
                    "mimeType": "text/plain",
                    "body": { "data": URL_SAFE.encode("plain text") }
                },
                {
                    "mimeType": "text/html",
                    "body": { "data": URL_SAFE.encode("<p>rich text</p>") }
                }
            ]
        });
        assert_eq!(
            extract_html_body(&payload).as_deref(),
            Some("<p>rich text</p>")
        );
    }

    #[test]
    fn test_extract_html_body_missing() {
        let payload = json!({
            "mimeType": "text/plain",
            "body": { "data": URL_SAFE.encode("only plain") }
        });
        assert!(extract_html_body(&payload).is_none());
    }

    #[test]
    fn test_extract_html_body_from_nested_multipart() {
        let payload = json!({
            "mimeType": "multipart/mixed",
            "parts": [
                {
                    "mimeType": "multipart/alternative",
                    "parts": [
                        {
                            "mimeType": "text/plain",
                            "body": { "data": URL_SAFE.encode("plain text") }
                        },
                        {
                            "mimeType": "text/html",
                            "body": { "data": URL_SAFE.encode("<p>Nested HTML</p>") }
                        }
                    ]
                },
                {
                    "mimeType": "application/pdf",
                    "body": { "attachmentId": "att123" }
                }
            ]
        });
        assert_eq!(
            extract_html_body(&payload).as_deref(),
            Some("<p>Nested HTML</p>")
        );
    }

    #[test]
    fn test_resolve_html_body_uses_html_when_present() {
        let original = OriginalMessage {
            body_text: "ignored".to_string(),
            body_html: Some("<p>Real HTML</p>".to_string()),
            ..OriginalMessage::dry_run_placeholder("test")
        };
        assert_eq!(resolve_html_body(&original), "<p>Real HTML</p>");
    }

    #[test]
    fn test_resolve_html_body_escapes_plain_text_fallback() {
        let original = OriginalMessage {
            body_text: "Line 1 & <tag>\nLine 2\r\nLine 3".to_string(),
            body_html: None,
            ..OriginalMessage::dry_run_placeholder("test")
        };
        let result = resolve_html_body(&original);
        assert_eq!(
            result,
            "Line 1 &amp; &lt;tag&gt;<br>\r\nLine 2<br>\r\nLine 3"
        );
    }

    // --- Mailbox type tests ---

    #[test]
    fn test_mailbox_parse_bare_email() {
        let m = Mailbox::parse("alice@example.com");
        assert_eq!(m.email, "alice@example.com");
        assert!(m.name.is_none());
    }

    #[test]
    fn test_mailbox_parse_with_display_name() {
        let m = Mailbox::parse("Alice Smith <alice@example.com>");
        assert_eq!(m.email, "alice@example.com");
        assert_eq!(m.name.as_deref(), Some("Alice Smith"));
    }

    #[test]
    fn test_mailbox_parse_quoted_display_name() {
        let m = Mailbox::parse("\"Bob, Jr.\" <bob@example.com>");
        assert_eq!(m.email, "bob@example.com");
        assert_eq!(m.name.as_deref(), Some("Bob, Jr."));
    }

    #[test]
    fn test_mailbox_parse_malformed_no_closing_bracket() {
        let m = Mailbox::parse("Alice <alice@example.com");
        assert_eq!(m.email, "Alice <alice@example.com");
        assert!(m.name.is_none());
    }

    #[test]
    fn test_mailbox_parse_empty() {
        let m = Mailbox::parse("");
        assert_eq!(m.email, "");
        assert!(m.name.is_none());
    }

    #[test]
    fn test_mailbox_parse_empty_angle_brackets() {
        let m = Mailbox::parse("Alice <>");
        // Empty email inside angle brackets
        assert_eq!(m.email, "");
        assert_eq!(m.name.as_deref(), Some("Alice"));
    }

    #[test]
    fn test_mailbox_parse_strips_crlf_injection_in_email() {
        let m = Mailbox::parse("foo@bar.com\r\nBcc: evil@attacker.com");
        assert_eq!(m.email, "foo@bar.comBcc: evil@attacker.com");
        assert!(!m.email.contains('\r'));
        assert!(!m.email.contains('\n'));
    }

    #[test]
    fn test_mailbox_parse_strips_crlf_injection_in_angle_bracket_email() {
        let m = Mailbox::parse("Alice <foo@bar.com\r\nBcc: evil@attacker.com>");
        assert!(!m.email.contains('\r'));
        assert!(!m.email.contains('\n'));
        assert!(m.email.contains("foo@bar.com"));
    }

    #[test]
    fn test_mailbox_parse_strips_control_chars_from_name() {
        let m = Mailbox::parse("Alice\0Bob <alice@example.com>");
        assert_eq!(m.name.as_deref(), Some("AliceBob"));
        assert!(!m.name.unwrap().contains('\0'));
    }

    #[test]
    fn test_mailbox_parse_strips_null_bytes_from_email() {
        let m = Mailbox::parse("alice\0@example.com");
        assert_eq!(m.email, "alice@example.com");
    }

    #[test]
    fn test_mailbox_parse_strips_tab_from_email() {
        let m = Mailbox::parse("alice\t@example.com");
        assert_eq!(m.email, "alice@example.com");
    }

    #[test]
    fn test_mailbox_parse_non_ascii_display_name() {
        let m = Mailbox::parse("田中太郎 <tanaka@example.com>");
        assert_eq!(m.email, "tanaka@example.com");
        assert_eq!(m.name.as_deref(), Some("田中太郎"));

        // Verify non-ASCII name flows through to mail-builder without panic
        // and gets RFC 2047 encoded (replacing hand-rolled encode_address_header from #482)
        let mb = mail_builder::MessageBuilder::new()
            .to(to_mb_address(&m))
            .subject("test")
            .text_body("body");
        let raw = mb.write_to_string().unwrap();
        assert!(raw.contains("tanaka@example.com"));
        assert!(!raw.contains("田中太郎")); // raw CJK should be RFC 2047 encoded
        assert!(raw.contains("=?utf-8?")); // encoded-word present
    }

    #[test]
    fn test_from_header_with_non_ascii_display_name_is_rfc2047_encoded() {
        // Regression test for issue #30: gmail_reply MCP tool omitted the From header,
        // letting Gmail inject raw UTF-8 bytes that SMTPUTF8-unaware clients show as mojibake.
        // After the fix, mcp_compose_reply resolves the sender (resolve_sender_from_identities)
        // and passes the result to
        // apply_optional_headers — verify that path produces RFC 2047-encoded output.
        let sender = [Mailbox::parse("山田 太郎 <yamada@example.com>")];
        let recipient = [Mailbox::parse("bob@example.com")];
        let mb = mail_builder::MessageBuilder::new()
            .to(to_mb_address_list(&recipient))
            .subject("Re: Test");
        let mb = apply_optional_headers(mb, Some(&sender), None, None);
        let raw = mb.write_to_string().unwrap();

        let from_line = extract_header(&raw, "From").expect("From header must be present");
        assert!(
            from_line.contains("yamada@example.com"),
            "email address must be preserved"
        );
        assert!(
            !from_line.contains("山田") && !from_line.contains("太郎"),
            "raw CJK must not appear in From header"
        );
        assert!(
            from_line.contains("=?utf-8?"),
            "From header must use RFC 2047 encoding"
        );
    }

    #[test]
    fn test_mailbox_parse_list() {
        let list = Mailbox::parse_list("alice@example.com, Bob <bob@example.com>");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].email, "alice@example.com");
        assert_eq!(list[1].email, "bob@example.com");
        assert_eq!(list[1].name.as_deref(), Some("Bob"));
    }

    #[test]
    fn test_mailbox_parse_list_with_quoted_comma() {
        let list = Mailbox::parse_list(r#""Doe, John" <john@example.com>, alice@example.com"#);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].email, "john@example.com");
        assert_eq!(list[0].name.as_deref(), Some("Doe, John"));
        assert_eq!(list[1].email, "alice@example.com");
    }

    #[test]
    fn test_mailbox_parse_list_filters_empty_emails() {
        // Empty string → empty vec
        assert!(Mailbox::parse_list("").is_empty());

        // Whitespace-only commas → empty vec
        assert!(Mailbox::parse_list("  ,  ,  ").is_empty());

        // Trailing comma → no phantom entry
        let list = Mailbox::parse_list("alice@example.com,");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].email, "alice@example.com");

        // Leading comma
        let list = Mailbox::parse_list(",alice@example.com");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].email, "alice@example.com");

        // Empty angle brackets filtered
        let list = Mailbox::parse_list("Alice <>, bob@example.com");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].email, "bob@example.com");
    }

    #[test]
    fn test_mailbox_display() {
        let bare = Mailbox {
            name: None,
            email: "alice@example.com".to_string(),
        };
        assert_eq!(bare.to_string(), "alice@example.com");

        let named = Mailbox {
            name: Some("Alice".to_string()),
            email: "alice@example.com".to_string(),
        };
        assert_eq!(named.to_string(), "Alice <alice@example.com>");
    }

    /// Regression test for PR #513: display names with RFC 2822 special characters
    /// (commas, parens, colons, etc.) must be properly quoted in the To: header
    /// so Gmail does not reject them with "Invalid To header".
    #[test]
    fn test_rfc2822_display_name_quoting_via_mail_builder() {
        let test_cases = [
            ("Anderson, Rich (CORP)", "rich@example.com", "comma/parens"),
            ("Dr. Smith: Chief", "smith@example.com", "colon"),
            ("O'Brien & Co.", "ob@example.com", "dot/ampersand"),
        ];

        for (name, email, description) in test_cases {
            let m = Mailbox {
                name: Some(name.to_string()),
                email: email.to_string(),
            };
            let raw = mail_builder::MessageBuilder::new()
                .to(to_mb_address(&m))
                .subject("test")
                .text_body("body")
                .write_to_string()
                .unwrap();
            let to_line = raw
                .lines()
                .find(|l| l.starts_with("To:"))
                .unwrap_or_else(|| panic!("No To: header for case: {description}"));

            let quoted = format!("\"{name}\"");
            assert!(
                to_line.contains(&quoted) || to_line.contains("=?utf-8?"),
                "Display name with {description} must be quoted: {to_line}"
            );
        }
    }

    #[test]
    fn test_strip_angle_brackets() {
        assert_eq!(strip_angle_brackets("<abc@example.com>"), "abc@example.com");
        assert_eq!(strip_angle_brackets("abc@example.com"), "abc@example.com");
        assert_eq!(
            strip_angle_brackets("  <abc@example.com>  "),
            "abc@example.com"
        );
    }

    #[test]
    fn test_build_references_chain() {
        // Empty references + message ID
        let original = OriginalMessage {
            message_id: "msg-1@example.com".to_string(),
            ..Default::default()
        };
        assert_eq!(build_references_chain(&original), vec!["msg-1@example.com"]);

        // Existing references + message ID
        let original = OriginalMessage {
            message_id: "msg-2@example.com".to_string(),
            references: vec![
                "msg-0@example.com".to_string(),
                "msg-1@example.com".to_string(),
            ],
            ..Default::default()
        };
        assert_eq!(
            build_references_chain(&original),
            vec![
                "msg-0@example.com",
                "msg-1@example.com",
                "msg-2@example.com"
            ]
        );

        // Empty message ID doesn't add to chain
        let original = OriginalMessage {
            message_id: String::new(),
            references: vec!["msg-0@example.com".to_string()],
            ..Default::default()
        };
        assert_eq!(build_references_chain(&original), vec!["msg-0@example.com"]);
    }

    // --- HTML fidelity helper tests ---

    #[test]
    fn test_format_sender_for_attribution() {
        // Bare email
        let bare = Mailbox::parse("alice@example.com");
        assert_eq!(
            format_sender_for_attribution(&bare),
            "<a href=\"mailto:alice%40example%2Ecom\">alice@example.com</a>"
        );
        // Name <email>
        let named = Mailbox::parse("Alice Smith <alice@example.com>");
        assert_eq!(
            format_sender_for_attribution(&named),
            "Alice Smith &lt;<a href=\"mailto:alice%40example%2Ecom\">alice@example.com</a>&gt;"
        );
        // Special chars in name
        let special = Mailbox::parse("O'Brien & Co <ob@example.com>");
        assert_eq!(
            format_sender_for_attribution(&special),
            "O&#39;Brien &amp; Co &lt;<a href=\"mailto:ob%40example%2Ecom\">ob@example.com</a>&gt;"
        );
    }

    #[test]
    fn test_format_email_link_prevents_mailto_injection() {
        // A crafted email with ?cc= must be percent-encoded in the href so the
        // browser does not interpret it as a mailto parameter.
        let link = format_email_link("user@example.com?cc=evil@attacker.com");
        assert!(link.contains("mailto:"));
        // The href must not contain raw ?cc= (it should be percent-encoded)
        assert!(!link.contains("mailto:user@example.com?cc="));
        assert!(link.contains("%3F")); // ? encoded
        assert!(link.contains("%3D")); // = encoded
    }

    #[test]
    fn test_format_address_list_with_links() {
        let single = vec![Mailbox::parse("alice@example.com")];
        assert_eq!(
            format_address_list_with_links(&single),
            "<a href=\"mailto:alice%40example%2Ecom\">alice@example.com</a>"
        );
        let multi = vec![
            Mailbox::parse("alice@example.com"),
            Mailbox::parse("bob@example.com"),
        ];
        assert_eq!(
            format_address_list_with_links(&multi),
            "<a href=\"mailto:alice%40example%2Ecom\">alice@example.com</a>, \
             <a href=\"mailto:bob%40example%2Ecom\">bob@example.com</a>"
        );
        let with_name = Mailbox::parse_list(r#""Doe, John" <john@example.com>, alice@example.com"#);
        assert_eq!(
            format_address_list_with_links(&with_name),
            "Doe, John &lt;<a href=\"mailto:john%40example%2Ecom\">john@example.com</a>&gt;, \
             <a href=\"mailto:alice%40example%2Ecom\">alice@example.com</a>"
        );
        assert_eq!(format_address_list_with_links(&[]), "");
    }

    #[test]
    fn test_format_date_for_attribution() {
        assert_eq!(
            format_date_for_attribution("Wed, 04 Mar 2026 15:01:00 +0000"),
            "Wed, Mar 4, 2026 at 3:01\u{202f}PM"
        );
        assert_eq!(
            format_date_for_attribution("Jan 1 <2026>"),
            "Jan 1 &lt;2026&gt;"
        );
    }

    #[test]
    fn test_format_forward_from() {
        let named = Mailbox::parse("Alice Smith <alice@example.com>");
        assert_eq!(
            format_forward_from(&named),
            "<strong class=\"gmail_sendername\" dir=\"auto\">Alice Smith</strong> \
             <span dir=\"auto\">&lt;<a href=\"mailto:alice%40example%2Ecom\">alice@example.com</a>&gt;</span>"
        );
        let bare = Mailbox::parse("alice@example.com");
        assert_eq!(
            format_forward_from(&bare),
            "<strong class=\"gmail_sendername\" dir=\"auto\">alice@example.com</strong> \
             <span dir=\"auto\">&lt;<a href=\"mailto:alice%40example%2Ecom\">alice@example.com</a>&gt;</span>"
        );
    }

    #[test]
    fn test_split_raw_mailbox_list() {
        assert_eq!(
            split_raw_mailbox_list("alice@example.com, bob@example.com"),
            vec!["alice@example.com", "bob@example.com"]
        );
        assert_eq!(
            split_raw_mailbox_list("alice@example.com"),
            vec!["alice@example.com"]
        );
        assert!(split_raw_mailbox_list("").is_empty());
        assert_eq!(
            split_raw_mailbox_list(r#""Doe, John" <john@example.com>, alice@example.com"#),
            vec![r#""Doe, John" <john@example.com>"#, "alice@example.com"]
        );
        assert_eq!(
            split_raw_mailbox_list(r#""Doe \"JD, Sr\"" <john@example.com>, alice@example.com"#),
            vec![
                r#""Doe \"JD, Sr\"" <john@example.com>"#,
                "alice@example.com"
            ]
        );
        assert_eq!(
            split_raw_mailbox_list(r#""Trail\\" <t@example.com>, b@example.com"#),
            vec![r#""Trail\\" <t@example.com>"#, "b@example.com"]
        );
    }

    #[test]
    fn test_parse_optional_trimmed() {
        let cmd = Command::new("test")
            .arg(Arg::new("flag").long("flag"))
            .arg(Arg::new("empty").long("empty"))
            .arg(Arg::new("ws").long("ws"));

        // Present, non-empty value
        let matches = cmd
            .clone()
            .try_get_matches_from(["test", "--flag", "value"])
            .unwrap();
        assert_eq!(
            parse_optional_trimmed(&matches, "flag"),
            Some("value".to_string())
        );

        // Absent argument
        let matches = cmd.clone().try_get_matches_from(["test"]).unwrap();
        assert!(parse_optional_trimmed(&matches, "flag").is_none());

        // Whitespace-only becomes None
        let matches = cmd
            .clone()
            .try_get_matches_from(["test", "--ws", "  "])
            .unwrap();
        assert!(parse_optional_trimmed(&matches, "ws").is_none());

        // Empty string becomes None
        let matches = cmd.try_get_matches_from(["test", "--empty", ""]).unwrap();
        assert!(parse_optional_trimmed(&matches, "empty").is_none());
    }

    // --- Attachment tests ---

    fn make_attach_matches(args: &[&str]) -> ArgMatches {
        let cmd = Command::new("test").arg(
            Arg::new("attach")
                .short('a')
                .long("attach")
                .action(ArgAction::Append),
        );
        cmd.try_get_matches_from(args).unwrap()
    }

    #[test]
    fn test_attachment_single_file() {
        let att = Attachment {
            filename: "report.pdf".to_string(),
            content_type: "application/pdf".to_string(),
            data: b"fake pdf data".to_vec(),
            content_id: None,
        };
        let mb = mail_builder::MessageBuilder::new()
            .to(MbAddress::new_address(None::<&str>, "test@example.com"))
            .subject("test");
        let raw = finalize_message(mb, "Body", false, &[att]).unwrap();

        assert!(raw.contains("multipart/mixed"));
        assert!(raw.contains("report.pdf"));
        assert!(raw.contains("application/pdf"));
        assert!(raw.contains("Body"));
    }

    #[test]
    fn test_attachment_multiple_files() {
        let attachments = vec![
            Attachment {
                filename: "a.pdf".to_string(),
                content_type: "application/pdf".to_string(),
                data: b"pdf data".to_vec(),
                content_id: None,
            },
            Attachment {
                filename: "b.csv".to_string(),
                content_type: "text/csv".to_string(),
                data: b"csv data".to_vec(),
                content_id: None,
            },
        ];
        let mb = mail_builder::MessageBuilder::new()
            .to(MbAddress::new_address(None::<&str>, "test@example.com"))
            .subject("test");
        let raw = finalize_message(mb, "Body", false, &attachments).unwrap();

        assert!(raw.contains("multipart/mixed"));
        assert!(raw.contains("a.pdf"));
        assert!(raw.contains("b.csv"));
    }

    #[test]
    fn test_attachment_with_html_body() {
        let att = Attachment {
            filename: "image.png".to_string(),
            content_type: "image/png".to_string(),
            data: vec![0x89, 0x50, 0x4E, 0x47],
            content_id: None,
        };
        let mb = mail_builder::MessageBuilder::new()
            .to(MbAddress::new_address(None::<&str>, "test@example.com"))
            .subject("test");
        let raw = finalize_message(mb, "<p>Hello</p>", true, &[att]).unwrap();
        let decoded = strip_qp_soft_breaks(&raw);

        assert!(raw.contains("multipart/mixed"));
        assert!(decoded.contains("text/html"));
        assert!(decoded.contains("<p>Hello</p>"));
        assert!(raw.contains("image.png"));
    }

    #[test]
    fn test_attachment_empty_produces_no_multipart() {
        let mb = mail_builder::MessageBuilder::new()
            .to(MbAddress::new_address(None::<&str>, "test@example.com"))
            .subject("test");
        let raw = finalize_message(mb, "Body", false, &[]).unwrap();

        assert!(!raw.contains("multipart/mixed"));
        assert!(raw.contains("text/plain"));
    }

    #[test]
    fn test_parse_attachments_rejects_control_chars() {
        let matches = make_attach_matches(&["test", "-a", "file\0name.pdf"]);
        let err = parse_attachments(&matches).unwrap_err();
        assert!(err.to_string().contains("control characters"));
    }

    #[test]
    fn test_parse_attachments_rejects_directory() {
        // Use a relative directory that exists in CWD
        let matches = make_attach_matches(&["test", "-a", "src"]);
        let err = parse_attachments(&matches).unwrap_err();
        assert!(err.to_string().contains("not a regular file"));
    }

    #[test]
    fn test_parse_attachments_empty_returns_empty_vec() {
        let matches = make_attach_matches(&["test"]);
        let attachments = parse_attachments(&matches).unwrap();
        assert!(attachments.is_empty());
    }

    #[test]
    fn test_parse_attachments_reads_real_file() {
        use std::io::Write;
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let dir = tempfile::tempdir_in(&cwd).unwrap();
        let file_path = dir.path().join("test.txt");
        let mut f = std::fs::File::create(&file_path).unwrap();
        f.write_all(b"hello world").unwrap();
        drop(f);

        let path_str = file_path.to_str().unwrap().to_string();
        let matches = make_attach_matches(&["test", "-a", &path_str]);
        let attachments = parse_attachments(&matches).unwrap();

        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].filename, "test.txt");
        assert_eq!(attachments[0].content_type, "text/plain");
        assert_eq!(attachments[0].data, b"hello world");
    }

    #[test]
    fn test_parse_attachments_nonexistent_file() {
        let matches = make_attach_matches(&["test", "-a", "nonexistent_file.pdf"]);
        let err = parse_attachments(&matches).unwrap_err();
        assert!(
            err.to_string().contains("nonexistent_file.pdf"),
            "error should include the path: {}",
            err
        );
    }

    #[test]
    fn test_parse_attachments_unknown_extension_falls_back_to_octet_stream() {
        use std::io::Write;
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let dir = tempfile::tempdir_in(&cwd).unwrap();
        let file_path = dir.path().join("data.zzqqxx");
        let mut f = std::fs::File::create(&file_path).unwrap();
        f.write_all(b"unknown format").unwrap();
        drop(f);

        let path_str = file_path.to_str().unwrap().to_string();
        let matches = make_attach_matches(&["test", "-a", &path_str]);
        let attachments = parse_attachments(&matches).unwrap();

        assert_eq!(attachments[0].content_type, "application/octet-stream");
    }

    #[test]
    fn test_parse_attachments_size_limit_accumulates() {
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let dir = tempfile::tempdir_in(&cwd).unwrap();

        // Create two files whose combined size exceeds MAX_TOTAL_ATTACHMENT_BYTES
        let file1 = dir.path().join("big1.bin");
        let file2 = dir.path().join("big2.bin");
        // Each file is just over half the limit
        let half_plus_one = (MAX_TOTAL_ATTACHMENT_BYTES / 2 + 1) as usize;
        std::fs::write(&file1, vec![0u8; half_plus_one]).unwrap();
        std::fs::write(&file2, vec![0u8; half_plus_one]).unwrap();

        let path1 = file1.to_str().unwrap().to_string();
        let path2 = file2.to_str().unwrap().to_string();
        let matches = make_attach_matches(&["test", "-a", &path1, "-a", &path2]);
        let err = parse_attachments(&matches).unwrap_err();
        assert!(
            err.to_string().contains("exceeds"),
            "error should mention exceeding limit: {}",
            err
        );

        // A single file under the limit should succeed
        let matches = make_attach_matches(&["test", "-a", &path1]);
        assert!(parse_attachments(&matches).is_ok());
    }

    #[test]
    fn test_parse_attachments_rejects_empty_file() {
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let dir = tempfile::tempdir_in(&cwd).unwrap();
        let file_path = dir.path().join("empty.txt");
        std::fs::write(&file_path, b"").unwrap();

        let path_str = file_path.to_str().unwrap().to_string();
        let matches = make_attach_matches(&["test", "-a", &path_str]);
        let err = parse_attachments(&matches).unwrap_err();
        assert!(
            err.to_string().contains("empty (0 bytes)"),
            "error should mention empty file: {}",
            err
        );
    }

    // --- resolve_sender_from_identities tests ---

    #[test]
    fn test_parse_send_as_response() {
        let body = serde_json::json!({
            "sendAs": [
                {
                    "sendAsEmail": "malo@intelligence.org",
                    "displayName": "Malo Bourgon",
                    "replyToAddress": "",
                    "signature": "",
                    "isPrimary": true,
                    "isDefault": true,
                    "treatAsAlias": false,
                    "verificationStatus": "accepted"
                },
                {
                    "sendAsEmail": "malo@work.com",
                    "displayName": "Malo (Work)",
                    "replyToAddress": "",
                    "signature": "",
                    "isPrimary": false,
                    "isDefault": false,
                    "treatAsAlias": true,
                    "verificationStatus": "accepted"
                },
                {
                    "sendAsEmail": "noreply@example.com",
                    "displayName": "",
                    "isPrimary": false,
                    "isDefault": false,
                    "verificationStatus": "accepted"
                }
            ]
        });

        let ids = parse_send_as_response(&body);
        assert_eq!(ids.len(), 3);

        assert_eq!(ids[0].mailbox.email, "malo@intelligence.org");
        assert_eq!(ids[0].mailbox.name.as_deref(), Some("Malo Bourgon"));
        assert!(ids[0].is_default);

        assert_eq!(ids[1].mailbox.email, "malo@work.com");
        assert_eq!(ids[1].mailbox.name.as_deref(), Some("Malo (Work)"));
        assert!(!ids[1].is_default);

        // Empty displayName becomes None
        assert_eq!(ids[2].mailbox.email, "noreply@example.com");
        assert!(ids[2].mailbox.name.is_none());
        assert!(!ids[2].is_default);
    }

    #[test]
    fn test_parse_send_as_response_empty() {
        let body = serde_json::json!({});
        let ids = parse_send_as_response(&body);
        assert!(ids.is_empty());
    }

    #[test]
    fn test_parse_send_as_response_skips_missing_email() {
        let body = serde_json::json!({
            "sendAs": [
                { "displayName": "No Email", "isDefault": true },
                { "sendAsEmail": "valid@example.com", "isDefault": false }
            ]
        });
        let ids = parse_send_as_response(&body);
        assert_eq!(ids.len(), 1);
        assert_eq!(ids[0].mailbox.email, "valid@example.com");
    }

    fn make_identities() -> Vec<SendAsIdentity> {
        vec![
            SendAsIdentity {
                mailbox: Mailbox {
                    name: Some("Malo Bourgon".to_string()),
                    email: "malo@intelligence.org".to_string(),
                },
                is_default: true,
            },
            SendAsIdentity {
                mailbox: Mailbox {
                    name: Some("Malo (Work)".to_string()),
                    email: "malo@work.com".to_string(),
                },
                is_default: false,
            },
        ]
    }

    #[test]
    fn test_resolve_sender_no_from_returns_default() {
        let ids = make_identities();
        let result = resolve_sender_from_identities(None, &ids);
        let addrs = result.unwrap();
        assert_eq!(addrs.len(), 1);
        assert_eq!(addrs[0].email, "malo@intelligence.org");
        assert_eq!(addrs[0].name.as_deref(), Some("Malo Bourgon"));
    }

    #[test]
    fn test_resolve_sender_bare_email_enriched() {
        let ids = make_identities();
        let from = [Mailbox::parse("malo@work.com")];
        let result = resolve_sender_from_identities(Some(&from), &ids);
        let addrs = result.unwrap();
        assert_eq!(addrs[0].email, "malo@work.com");
        assert_eq!(addrs[0].name.as_deref(), Some("Malo (Work)"));
    }

    #[test]
    fn test_resolve_sender_bare_email_case_insensitive() {
        let ids = make_identities();
        let from = [Mailbox::parse("Malo@Work.Com")];
        let result = resolve_sender_from_identities(Some(&from), &ids);
        let addrs = result.unwrap();
        assert_eq!(addrs[0].name.as_deref(), Some("Malo (Work)"));
    }

    #[test]
    fn test_resolve_sender_bare_email_not_in_list_passes_through() {
        let ids = make_identities();
        let from = [Mailbox::parse("unknown@example.com")];
        let result = resolve_sender_from_identities(Some(&from), &ids);
        let addrs = result.unwrap();
        assert_eq!(addrs[0].email, "unknown@example.com");
        assert!(addrs[0].name.is_none());
    }

    #[test]
    fn test_resolve_sender_with_display_name_returns_as_is() {
        let ids = make_identities();
        let from = [Mailbox::parse("Custom Name <malo@work.com>")];
        let result = resolve_sender_from_identities(Some(&from), &ids);
        let addrs = result.unwrap();
        assert_eq!(addrs[0].email, "malo@work.com");
        assert_eq!(addrs[0].name.as_deref(), Some("Custom Name"));
    }

    #[test]
    fn test_resolve_sender_mixed_enriches_only_bare() {
        let ids = make_identities();
        let from = [
            Mailbox::parse("Custom <malo@intelligence.org>"),
            Mailbox::parse("malo@work.com"),
        ];
        let result = resolve_sender_from_identities(Some(&from), &ids);
        let addrs = result.unwrap();
        // First has explicit name — kept as-is
        assert_eq!(addrs[0].name.as_deref(), Some("Custom"));
        // Second was bare — enriched from send-as list
        assert_eq!(addrs[1].name.as_deref(), Some("Malo (Work)"));
    }

    #[test]
    fn test_resolve_sender_no_default_in_list() {
        let ids = vec![SendAsIdentity {
            mailbox: Mailbox {
                name: Some("Alias".to_string()),
                email: "alias@example.com".to_string(),
            },
            is_default: false,
        }];
        let result = resolve_sender_from_identities(None, &ids);
        assert!(result.is_none());
    }

    #[test]
    fn test_resolve_sender_empty_display_name_treated_as_none() {
        let ids = vec![SendAsIdentity {
            mailbox: Mailbox {
                name: None,
                email: "bare@example.com".to_string(),
            },
            is_default: true,
        }];
        let result = resolve_sender_from_identities(None, &ids);
        let addrs = result.unwrap();
        assert_eq!(addrs[0].email, "bare@example.com");
        assert!(addrs[0].name.is_none());
    }

    // --- parse_profile_display_name tests (OIDC userinfo responses) ---

    #[test]
    fn test_parse_profile_display_name() {
        // OIDC userinfo response shape — flat object with top-level `name`.
        let body = serde_json::json!({
            "sub": "112118466613566642951",
            "name": "Malo Bourgon",
            "given_name": "Malo",
            "family_name": "Bourgon",
            "picture": "https://lh3.googleusercontent.com/a/example",
            "email": "malo@example.com",
            "email_verified": true,
            "locale": "en"
        });
        assert_eq!(
            parse_profile_display_name(&body).as_deref(),
            Some("Malo Bourgon")
        );
    }

    // --- Payload walker tests ---

    fn base64url(s: &str) -> String {
        URL_SAFE.encode(s)
    }

    fn base64url_no_pad(s: &str) -> String {
        URL_SAFE_NO_PAD.encode(s)
    }

    #[test]
    fn test_extract_payload_contents_unpadded_base64() {
        // Gmail API returns base64url without padding; ensure we decode it correctly.
        let text_data = base64url_no_pad("Hello plain text");
        let html_data = base64url_no_pad("<p>Hello HTML</p>");
        assert!(!text_data.ends_with('='), "test data must be unpadded");
        let payload = json!({
            "mimeType": "multipart/alternative",
            "parts": [
                { "mimeType": "text/plain", "body": { "data": text_data, "size": 16 } },
                { "mimeType": "text/html", "body": { "data": html_data, "size": 18 } },
            ]
        });
        let contents = extract_payload_contents(&payload);
        assert_eq!(contents.body_text.as_deref(), Some("Hello plain text"));
        assert_eq!(contents.body_html.as_deref(), Some("<p>Hello HTML</p>"));
    }

    #[test]
    fn test_extract_payload_contents_simple() {
        let text_data = base64url("Hello plain text");
        let html_data = base64url("<p>Hello HTML</p>");
        let payload = json!({
            "mimeType": "multipart/alternative",
            "parts": [
                { "mimeType": "text/plain", "body": { "data": text_data, "size": 16 } },
                { "mimeType": "text/html", "body": { "data": html_data, "size": 18 } },
            ]
        });
        let contents = extract_payload_contents(&payload);
        assert_eq!(contents.body_text.as_deref(), Some("Hello plain text"));
        assert_eq!(contents.body_html.as_deref(), Some("<p>Hello HTML</p>"));
        assert!(contents.parts.is_empty());
    }

    #[test]
    fn test_extract_payload_contents_with_attachment() {
        let text_data = base64url("Body text");
        let payload = json!({
            "mimeType": "multipart/mixed",
            "parts": [
                { "mimeType": "text/plain", "body": { "data": text_data, "size": 9 } },
                {
                    "mimeType": "application/pdf",
                    "filename": "report.pdf",
                    "body": { "attachmentId": "ATT123", "size": 1024 },
                    "headers": [
                        { "name": "Content-Disposition", "value": "attachment; filename=\"report.pdf\"" }
                    ]
                }
            ]
        });
        let contents = extract_payload_contents(&payload);
        assert_eq!(contents.body_text.as_deref(), Some("Body text"));
        assert_eq!(contents.parts.len(), 1);
        assert_eq!(contents.parts[0].filename, "report.pdf");
        assert_eq!(contents.parts[0].content_type, "application/pdf");
        assert_eq!(contents.parts[0].attachment_id, "ATT123");
        assert_eq!(contents.parts[0].size, 1024);
        assert!(!contents.parts[0].is_inline());
        assert!(contents.parts[0].content_id.is_none());
    }

    #[test]
    fn test_extract_payload_contents_with_inline_image() {
        let text_data = base64url("Body");
        let html_data = base64url("<p>See <img src=\"cid:img1@example.com\"></p>");
        let payload = json!({
            "mimeType": "multipart/related",
            "parts": [
                {
                    "mimeType": "multipart/alternative",
                    "parts": [
                        { "mimeType": "text/plain", "body": { "data": text_data, "size": 4 } },
                        { "mimeType": "text/html", "body": { "data": html_data, "size": 40 } },
                    ]
                },
                {
                    "mimeType": "image/png",
                    "filename": "photo.png",
                    "body": { "attachmentId": "INLINE1", "size": 5000 },
                    "headers": [
                        { "name": "Content-ID", "value": "<img1@example.com>" },
                        { "name": "Content-Disposition", "value": "inline; filename=\"photo.png\"" }
                    ]
                }
            ]
        });
        let contents = extract_payload_contents(&payload);
        assert_eq!(contents.parts.len(), 1);
        assert!(contents.parts[0].is_inline());
        assert_eq!(
            contents.parts[0].content_id.as_deref(),
            Some("img1@example.com")
        );
        assert_eq!(contents.parts[0].filename, "photo.png");
    }

    #[test]
    fn test_extract_payload_contents_no_filename_synthesis() {
        let payload = json!({
            "mimeType": "multipart/mixed",
            "parts": [
                { "mimeType": "text/plain", "body": { "data": base64url("hi"), "size": 2 } },
                {
                    "mimeType": "image/jpeg",
                    "filename": "",
                    "body": { "attachmentId": "ATT_NO_NAME", "size": 500 },
                    "headers": []
                }
            ]
        });
        let contents = extract_payload_contents(&payload);
        assert_eq!(contents.parts.len(), 1);
        assert_eq!(contents.parts[0].filename, "part-0.jpg");
        assert!(!contents.parts[0].is_inline());
    }

    #[test]
    fn test_content_id_normalization() {
        let payload = json!({
            "mimeType": "image/png",
            "filename": "logo.png",
            "body": { "attachmentId": "CID_TEST", "size": 100 },
            "headers": [
                { "name": "Content-ID", "value": "<logo@company.com>" }
            ]
        });
        let contents = extract_payload_contents(&payload);
        assert_eq!(contents.parts.len(), 1);
        // Angle brackets should be stripped
        assert_eq!(
            contents.parts[0].content_id.as_deref(),
            Some("logo@company.com")
        );
    }

    #[test]
    fn test_content_id_crlf_injection_sanitized() {
        // Content-ID is sender-controlled; CR/LF could inject MIME headers.
        // Verify that control characters are stripped.
        let payload = json!({
            "mimeType": "image/png",
            "filename": "evil.png",
            "body": { "attachmentId": "INJECT_TEST", "size": 100 },
            "headers": [
                { "name": "Content-ID", "value": "<img1@example.com\r\nX-Injected: yes>" }
            ]
        });
        let contents = extract_payload_contents(&payload);
        assert_eq!(contents.parts.len(), 1);
        // CR/LF stripped, part is still inline
        assert!(contents.parts[0].is_inline());
        let cid = contents.parts[0].content_id.as_deref().unwrap();
        assert!(!cid.contains('\r'));
        assert!(!cid.contains('\n'));
        assert_eq!(cid, "img1@example.comX-Injected: yes");
    }

    #[test]
    fn test_content_id_all_control_chars_becomes_none() {
        // A Content-ID that is entirely control characters should be treated as absent,
        // making the part a regular attachment instead of inline.
        let payload = json!({
            "mimeType": "image/png",
            "filename": "weird.png",
            "body": { "attachmentId": "EMPTY_CID", "size": 100 },
            "headers": [
                { "name": "Content-ID", "value": "<\r\n>" }
            ]
        });
        let contents = extract_payload_contents(&payload);
        assert_eq!(contents.parts.len(), 1);
        assert!(!contents.parts[0].is_inline());
        assert!(contents.parts[0].content_id.is_none());
    }

    #[test]
    fn test_parse_profile_display_name_empty() {
        let body = serde_json::json!({});
        assert!(parse_profile_display_name(&body).is_none());
    }

    #[test]
    fn test_parse_profile_display_name_empty_name() {
        let body = serde_json::json!({ "sub": "x", "name": "" });
        assert!(parse_profile_display_name(&body).is_none());
    }

    #[test]
    fn test_parse_profile_display_name_name_not_string() {
        let body = serde_json::json!({ "sub": "x", "name": 42 });
        assert!(parse_profile_display_name(&body).is_none());
    }

    // --- build_api_error tests ---

    #[test]
    fn test_build_api_error_parses_google_json_format() {
        let body = r#"{"error":{"code":403,"message":"Insufficient Permission","errors":[{"reason":"insufficientPermissions","domain":"global","message":"Insufficient Permission"}]}}"#;
        let err = build_api_error(403, body, "Test context");
        match err {
            GwsError::Api {
                code,
                message,
                reason,
                enable_url,
            } => {
                assert_eq!(code, 403);
                assert!(message.contains("Test context"));
                assert!(message.contains("Insufficient Permission"));
                assert_eq!(reason, "insufficientPermissions");
                assert!(enable_url.is_none());
            }
            _ => panic!("Expected GwsError::Api"),
        }
    }

    #[test]
    fn test_build_api_error_falls_back_to_raw_body() {
        let err = build_api_error(500, "Internal Server Error", "Test context");
        match err {
            GwsError::Api {
                code,
                message,
                reason,
                ..
            } => {
                assert_eq!(code, 500);
                assert!(message.contains("Internal Server Error"));
                assert_eq!(reason, "unknown");
            }
            _ => panic!("Expected GwsError::Api"),
        }
    }

    #[test]
    fn test_build_api_error_extracts_top_level_reason() {
        let body = r#"{"error":{"code":404,"message":"Not Found","reason":"notFound"}}"#;
        let err = build_api_error(404, body, "ctx");
        match err {
            GwsError::Api { reason, .. } => assert_eq!(reason, "notFound"),
            _ => panic!("Expected GwsError::Api"),
        }
    }

    #[test]
    fn test_build_api_error_access_not_configured_extracts_url() {
        let body = r#"{"error":{"code":403,"message":"People API has not been used in project 123 before or it is disabled. Enable it by visiting https://console.developers.google.com/apis/api/people.googleapis.com/overview?project=123 then retry.","errors":[{"reason":"accessNotConfigured"}]}}"#;
        let err = build_api_error(403, body, "ctx");
        match err {
            GwsError::Api {
                reason, enable_url, ..
            } => {
                assert_eq!(reason, "accessNotConfigured");
                assert!(enable_url.is_some());
                assert!(enable_url
                    .unwrap()
                    .contains("console.developers.google.com"));
            }
            _ => panic!("Expected GwsError::Api"),
        }
    }

    #[test]
    fn test_attachment_with_content_id_and_disposition_attachment_is_not_inline() {
        // Gmail gives Content-IDs to regular attachments (e.g., PDFs). A part
        // with Content-Disposition: attachment should be classified as a regular
        // attachment regardless of Content-ID presence.
        let payload = json!({
            "mimeType": "application/pdf",
            "filename": "report.pdf",
            "body": { "attachmentId": "PDF1", "size": 50000 },
            "headers": [
                { "name": "Content-Disposition", "value": "attachment; filename=\"report.pdf\"" },
                { "name": "Content-ID", "value": "<some-cid@example.com>" }
            ]
        });
        let contents = extract_payload_contents(&payload);
        assert_eq!(contents.parts.len(), 1);
        // Should be classified as regular attachment, NOT inline
        assert!(!contents.parts[0].is_inline());
        assert!(contents.parts[0].content_id.is_none());
    }

    #[test]
    fn test_extract_payload_contents_does_not_recurse_into_attachments() {
        // A message/rfc822 attachment has its own MIME subtree. The walker
        // should NOT recurse into it — the attached message's body and parts
        // should not leak into the top-level message.
        let payload = json!({
            "mimeType": "multipart/mixed",
            "parts": [
                {
                    "mimeType": "text/plain",
                    "body": { "data": base64url("Outer body"), "size": 10 }
                },
                {
                    "mimeType": "message/rfc822",
                    "filename": "attached.eml",
                    "body": { "attachmentId": "EML1", "size": 5000 },
                    "headers": [],
                    "parts": [
                        {
                            "mimeType": "text/plain",
                            "body": { "data": base64url("Inner body — should NOT be extracted"), "size": 40 }
                        },
                        {
                            "mimeType": "application/pdf",
                            "filename": "inner.pdf",
                            "body": { "attachmentId": "INNER_ATT", "size": 1000 },
                            "headers": []
                        }
                    ]
                }
            ]
        });
        let contents = extract_payload_contents(&payload);
        // Should extract the outer body text
        assert_eq!(contents.body_text.as_deref(), Some("Outer body"));
        // Should have exactly one part: the message/rfc822 attachment
        assert_eq!(contents.parts.len(), 1);
        assert_eq!(contents.parts[0].filename, "attached.eml");
        assert_eq!(contents.parts[0].attachment_id, "EML1");
        // The inner body and inner attachment should NOT appear
        assert_ne!(
            contents.body_text.as_deref(),
            Some("Inner body \u{2014} should NOT be extracted")
        );
    }

    #[test]
    fn test_header_case_insensitive() {
        let payload = json!({
            "mimeType": "image/gif",
            "filename": "spacer.gif",
            "body": { "attachmentId": "CASE_TEST", "size": 43 },
            "headers": [
                { "name": "content-id", "value": "<spacer@example.com>" },
                { "name": "content-disposition", "value": "inline" }
            ]
        });
        let contents = extract_payload_contents(&payload);
        assert_eq!(contents.parts.len(), 1);
        assert!(contents.parts[0].is_inline());
        assert_eq!(
            contents.parts[0].content_id.as_deref(),
            Some("spacer@example.com")
        );
    }

    #[test]
    fn test_filename_control_char_sanitization() {
        let payload = json!({
            "mimeType": "application/pdf",
            "filename": "report\x00\x0d.pdf",
            "body": { "attachmentId": "SANITIZE_TEST", "size": 100 },
            "headers": []
        });
        let contents = extract_payload_contents(&payload);
        assert_eq!(contents.parts.len(), 1);
        assert_eq!(contents.parts[0].filename, "report.pdf");
    }

    // --- finalize_message MIME structure tests ---

    #[test]
    fn test_finalize_message_html_inline_creates_multipart_related() {
        let attachments = vec![Attachment {
            filename: "photo.png".to_string(),
            content_type: "image/png".to_string(),
            data: vec![0x89, 0x50, 0x4E, 0x47],
            content_id: Some("img1@example.com".to_string()),
        }];
        let mb = mail_builder::MessageBuilder::new()
            .to(MbAddress::new_address(None::<&str>, "test@example.com"))
            .subject("test");
        let raw = finalize_message(
            mb,
            "<p>See <img src=\"cid:img1@example.com\"></p>",
            true,
            &attachments,
        )
        .unwrap();

        assert!(raw.contains("multipart/related"));
        assert!(raw.contains("text/html"));
        assert!(raw.contains("Content-ID: <img1@example.com>"));
        // Should NOT be multipart/mixed since there are no regular attachments
        assert!(!raw.contains("multipart/mixed"));
    }

    #[test]
    fn test_finalize_message_html_inline_and_attachment() {
        let attachments = vec![
            Attachment {
                filename: "photo.png".to_string(),
                content_type: "image/png".to_string(),
                data: vec![0x89, 0x50],
                content_id: Some("img1@example.com".to_string()),
            },
            Attachment {
                filename: "report.pdf".to_string(),
                content_type: "application/pdf".to_string(),
                data: b"pdf data".to_vec(),
                content_id: None,
            },
        ];
        let mb = mail_builder::MessageBuilder::new()
            .to(MbAddress::new_address(None::<&str>, "test@example.com"))
            .subject("test");
        let raw = finalize_message(mb, "<p>HTML body</p>", true, &attachments).unwrap();

        // Should have multipart/mixed wrapping multipart/related + regular attachment
        assert!(raw.contains("multipart/mixed"));
        assert!(raw.contains("multipart/related"));
        assert!(raw.contains("Content-ID: <img1@example.com>"));
        assert!(raw.contains("report.pdf"));
    }

    #[test]
    fn test_finalize_message_plain_text_downgrades_inline_to_attachment() {
        let attachments = vec![Attachment {
            filename: "photo.png".to_string(),
            content_type: "image/png".to_string(),
            data: vec![0x89, 0x50],
            content_id: Some("img1@example.com".to_string()),
        }];
        let mb = mail_builder::MessageBuilder::new()
            .to(MbAddress::new_address(None::<&str>, "test@example.com"))
            .subject("test");
        let raw = finalize_message(mb, "Plain text body", false, &attachments).unwrap();

        // Should NOT use multipart/related in plain text mode
        assert!(!raw.contains("multipart/related"));
        // Should be a regular attachment
        assert!(raw.contains("multipart/mixed"));
        assert!(raw.contains("photo.png"));
        // Content-ID should NOT appear
        assert!(!raw.contains("Content-ID: <img1@example.com>"));
    }

    // --- parse_original_message end-to-end with parts ---

    #[test]
    fn test_parse_original_message_populates_parts() {
        let msg = json!({
            "threadId": "thread1",
            "snippet": "fallback",
            "payload": {
                "mimeType": "multipart/mixed",
                "headers": [
                    { "name": "From", "value": "alice@example.com" },
                    { "name": "To", "value": "bob@example.com" },
                    { "name": "Subject", "value": "Files" },
                    { "name": "Message-ID", "value": "<msg1@example.com>" },
                ],
                "parts": [
                    {
                        "mimeType": "text/plain",
                        "body": { "data": base64url("Hello"), "size": 5 }
                    },
                    {
                        "mimeType": "application/pdf",
                        "filename": "report.pdf",
                        "body": { "attachmentId": "ATT1", "size": 2048 },
                        "headers": []
                    },
                    {
                        "mimeType": "image/png",
                        "filename": "photo.png",
                        "body": { "attachmentId": "ATT2", "size": 4096 },
                        "headers": [
                            { "name": "Content-ID", "value": "<img1@example.com>" }
                        ]
                    }
                ]
            }
        });
        let original = parse_original_message(&msg).unwrap();
        assert_eq!(original.body_text, "Hello");
        assert_eq!(original.parts.len(), 2);
        // First part: regular attachment
        assert_eq!(original.parts[0].filename, "report.pdf");
        assert!(!original.parts[0].is_inline());
        assert_eq!(original.parts[0].attachment_id, "ATT1");
        // Second part: inline image
        assert_eq!(original.parts[1].filename, "photo.png");
        assert!(original.parts[1].is_inline());
        assert_eq!(
            original.parts[1].content_id.as_deref(),
            Some("img1@example.com")
        );
    }

    // --- finalize_message with multiple inline images ---

    #[test]
    fn test_finalize_message_html_multiple_inline_images() {
        let attachments = vec![
            Attachment {
                filename: "img1.png".to_string(),
                content_type: "image/png".to_string(),
                data: vec![0x89, 0x50],
                content_id: Some("img1@example.com".to_string()),
            },
            Attachment {
                filename: "img2.jpg".to_string(),
                content_type: "image/jpeg".to_string(),
                data: vec![0xFF, 0xD8],
                content_id: Some("img2@example.com".to_string()),
            },
        ];
        let mb = mail_builder::MessageBuilder::new()
            .to(MbAddress::new_address(None::<&str>, "test@example.com"))
            .subject("test");
        let raw = finalize_message(
            mb,
            "<p><img src=\"cid:img1@example.com\"><img src=\"cid:img2@example.com\"></p>",
            true,
            &attachments,
        )
        .unwrap();

        assert!(raw.contains("multipart/related"));
        assert!(raw.contains("Content-ID: <img1@example.com>"));
        assert!(raw.contains("Content-ID: <img2@example.com>"));
    }

    // --- synthesize_filename direct tests ---

    #[test]
    fn test_synthesize_filename_jpeg() {
        assert_eq!(synthesize_filename(0, "image/jpeg"), "part-0.jpg");
    }

    #[test]
    fn test_synthesize_filename_svg() {
        assert_eq!(synthesize_filename(1, "image/svg+xml"), "part-1.svg");
    }

    #[test]
    fn test_synthesize_filename_octet_stream() {
        assert_eq!(
            synthesize_filename(2, "application/octet-stream"),
            "part-2.bin"
        );
    }

    #[test]
    fn test_synthesize_filename_no_slash() {
        assert_eq!(synthesize_filename(0, "weirdtype"), "part-0.bin");
    }

    // --- sanitize_remote_filename edge cases ---

    #[test]
    fn test_sanitize_remote_filename_all_control_chars() {
        // All control characters → falls back to synthesized name
        assert_eq!(
            sanitize_remote_filename("\x00\x01\x02", 0, "application/pdf"),
            "part-0.pdf"
        );
    }

    #[test]
    fn test_sanitize_remote_filename_whitespace_only() {
        assert_eq!(
            sanitize_remote_filename("   ", 0, "image/png"),
            "part-0.png"
        );
    }
}

// ---------------------------------------------------------------------------
// Fork-only: MCP bridge functions
//
// These pub(crate) façade functions expose internal helpers to the MCP server
// (src/mcp_server.rs) WITHOUT changing the visibility of upstream functions.
// When merging upstream, re-apply this block at the end of the file.
// ---------------------------------------------------------------------------

/// Compose a reply message for the MCP `gmail_reply` helper tool.
///
/// Fetches the original message metadata, resolves the reply recipient,
/// builds threading headers, and returns the RFC 2822 raw message together
/// with the thread ID so the caller can send it via the Gmail API.
pub(crate) async fn mcp_compose_reply(
    message_id: &str,
    body_text: &str,
    reply_all: bool,
    cc: Option<&[Mailbox]>,
    bcc: Option<&[Mailbox]>,
) -> Result<(String, Option<String>), GwsError> {
    // 1. Auth + fetch original message
    let token = crate::auth::get_token(&[GMAIL_SCOPE])
        .await
        .map_err(|e| GwsError::Auth(format!("Gmail auth failed: {e}")))?;
    let client = crate::client::build_client()?;
    let original = fetch_message_metadata(&client, &token, message_id).await?;

    // 2. The user's addresses: every send-as identity (required: without them
    // a message sent from an alias is not recognised as the user's own) and,
    // for reply-all, the primary address (required, as in `+reply-all`).
    let (all_identities, identities) = mcp_fetch_send_as(&client, &token).await?;
    let own_addresses: Vec<String> = all_identities
        .iter()
        .map(|i| i.mailbox.email.clone())
        .collect();
    // The primary address is always in the sendAs list; the profile lookup is
    // kept for reply-all only, as in `+reply-all`.
    let self_email = if reply_all {
        Some(reply::mcp_fetch_user_email(&client, &token).await?)
    } else {
        None
    };

    // 3. Sender: reply from the identity the original involves (the alias it
    // was sent from, or the alias it was addressed to), like Gmail web with
    // "Reply from the same address the message was sent to"; the user's Gmail
    // setting is not read. Otherwise the default identity.
    // The identities are already fetched, so the From is resolved from them
    // (resolve_sender would fetch the list again). A missing display name is
    // filled from the People API when the profile scope is granted, as
    // resolve_sender does (default identity only); otherwise the address
    // goes out without a name.
    let picked = pick_reply_identity(&original, &identities);
    let mut from_mailboxes = resolve_sender_from_identities(picked.as_deref(), &identities);
    // Only for the default identity: a non-default alias (a shared or role
    // address) without a display name is sent without the user's own name.
    if let (None, Some(addrs)) = (&picked, &from_mailboxes) {
        if addrs.len() == 1 && addrs[0].name.is_none() {
            let profile_scope = ["https://www.googleapis.com/auth/userinfo.profile"];
            if let Ok(profile_token) = crate::auth::get_token(&profile_scope).await {
                if let Ok(Some(name)) = fetch_profile_display_name(&client, &profile_token).await {
                    from_mailboxes = Some(vec![Mailbox {
                        name: Some(name),
                        email: addrs[0].email.clone(),
                    }]);
                }
            }
        }
    }
    let from_alias = from_mailboxes
        .as_ref()
        .and_then(|addrs| addrs.first())
        .map(|m| m.email.as_str());

    // 4. Recipients (same semantics as `+reply-all`, see `reply_recipients`).
    let (to_mailboxes, cc_mailboxes, bcc_mailboxes) = reply::reply_recipients(
        &original,
        reply_all,
        cc,
        bcc,
        self_email.as_deref(),
        from_alias,
        &own_addresses,
    )?;

    if to_mailboxes.is_empty() {
        return Err(GwsError::Validation(
            "No recipient could be determined from the original message".to_string(),
        ));
    }

    // 5. Subject
    let subject = if original.subject.to_lowercase().starts_with("re:") {
        original.subject.clone()
    } else {
        format!("Re: {}", original.subject)
    };

    // 6. Threading headers
    let refs = build_references_chain(&original);
    let threading = ThreadingHeaders {
        in_reply_to: &original.message_id,
        references: &refs,
    };

    // 7. Build RFC 2822 message. The From resolved in step 3 is set as an
    // RFC 2047-encoded header with display name; without it Gmail injects raw
    // UTF-8 bytes, which non-SMTPUTF8 clients display as mojibake (issue #30).
    let mb = mail_builder::MessageBuilder::new()
        .to(to_mb_address_list(&to_mailboxes))
        .subject(&subject);
    let mb = apply_optional_headers(
        mb,
        from_mailboxes.as_deref(),
        non_empty_slice(&cc_mailboxes),
        non_empty_slice(&bcc_mailboxes),
    );
    let mb = set_threading_headers(mb, &threading);
    let raw_message = finalize_message(mb, body_text, false, &[])?;

    Ok((raw_message, original.thread_id.clone()))
}

/// The user's send-as identities: every one (all of them are the user's own
/// addresses) and the ones usable as From (verification accepted, or no
/// status as for the primary address).
async fn mcp_fetch_send_as(
    client: &reqwest::Client,
    token: &str,
) -> Result<(Vec<SendAsIdentity>, Vec<SendAsIdentity>), GwsError> {
    let resp = crate::client::send_with_retry(|| {
        client
            .get("https://gmail.googleapis.com/gmail/v1/users/me/settings/sendAs")
            .bearer_auth(token)
    })
    .await
    .map_err(|e| GwsError::Other(anyhow::anyhow!("Failed to fetch sendAs settings: {e}")))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let body = resp
            .text()
            .await
            .unwrap_or_else(|_| "(error body unreadable)".to_string());
        return Err(build_api_error(
            status,
            &body,
            "Failed to fetch sendAs settings",
        ));
    }
    let body: Value = resp
        .json()
        .await
        .map_err(|e| GwsError::Other(anyhow::anyhow!("Failed to parse sendAs response: {e}")))?;
    Ok((
        parse_send_as_response(&body),
        parse_send_as_response(&usable_send_as(&body)),
    ))
}

/// Keep only the sendAs entries that are accepted (or carry no status).
fn usable_send_as(body: &Value) -> Value {
    let entries: Vec<Value> = body
        .get("sendAs")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter(|e| {
                    e.get("verificationStatus")
                        .and_then(|v| v.as_str())
                        .is_none_or(|s| s == "accepted")
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    json!({ "sendAs": entries })
}

/// The send-as identity a reply to `original` should come from: the one the
/// original was sent from (a reply to the user's own message), else the first
/// one it was addressed to (To, then CC). `None` means the default identity.
/// Only consulted when the user has more than one identity.
fn pick_reply_identity(
    original: &OriginalMessage,
    identities: &[SendAsIdentity],
) -> Option<Vec<Mailbox>> {
    if identities.len() < 2 {
        return None;
    }
    let find = |m: &Mailbox| {
        identities
            .iter()
            .find(|i| i.mailbox.email.eq_ignore_ascii_case(&m.email))
    };
    find(&original.from)
        .or_else(|| original.to.iter().find_map(find))
        .or_else(|| original.cc.iter().flatten().find_map(find))
        .filter(|i| !i.is_default)
        .map(|i| vec![i.mailbox.clone()])
}

/// Wrapper around the internal `build_send_metadata` for MCP use.
pub(crate) fn mcp_build_send_metadata(thread_id: Option<&str>, draft: bool) -> Option<String> {
    build_send_metadata(thread_id, draft)
}

/// MCP-facing helper mirroring the `+read` CLI command: fetch a Gmail message
/// and return a compact JSON object with the parsed headers and the decoded
/// body. Defaults to the `text/plain` body (falling back to the snippet) and
/// switches to the HTML body when `use_html` is set. Keeps the heavy raw API
/// payload (MIME parts, base64 blobs, DKIM/ARC headers) out of the agent's
/// context window — the motivation behind upstream googleworkspace/cli#438.
pub(crate) async fn mcp_read_message(
    message_id: &str,
    use_html: bool,
    include_headers: bool,
) -> Result<Value, GwsError> {
    let token = auth::get_token(&[GMAIL_READONLY_SCOPE])
        .await
        .map_err(|e| GwsError::Auth(format!("Gmail auth failed: {e}")))?;
    let client = crate::client::build_client()?;
    let msg = mcp_fetch_message_json(&client, &token, message_id).await?;
    let original = parse_original_message(&msg)?;
    // `original.body_text` falls back to the snippet when there is no
    // text/plain part; read the part itself to tell the two apart.
    let plain = msg
        .get("payload")
        .map(extract_payload_contents)
        .and_then(|c| c.body_text);
    let snippet = msg.get("snippet").and_then(|v| v.as_str()).unwrap_or("");

    Ok(build_read_result(
        &original,
        plain.as_deref(),
        snippet,
        use_html,
        include_headers,
    ))
}

/// The raw `users.messages.get?format=full` JSON of one message (the same
/// request as `fetch_message_metadata`, which returns only the parsed form).
async fn mcp_fetch_message_json(
    client: &reqwest::Client,
    token: &str,
    message_id: &str,
) -> Result<Value, GwsError> {
    let url = format!(
        "https://gmail.googleapis.com/gmail/v1/users/me/messages/{}",
        crate::validate::encode_path_segment(message_id)
    );
    let resp = crate::client::send_with_retry(|| {
        client
            .get(&url)
            .bearer_auth(token)
            .query(&[("format", "full")])
    })
    .await
    .map_err(|e| GwsError::Other(anyhow::anyhow!("Failed to fetch message: {e}")))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let body = resp
            .text()
            .await
            .unwrap_or_else(|_| "(error body unreadable)".to_string());
        return Err(build_api_error(
            status,
            &body,
            &format!("Failed to fetch message {message_id}"),
        ));
    }
    resp.json()
        .await
        .map_err(|e| GwsError::Other(anyhow::anyhow!("Failed to parse message: {e}")))
}

/// Shape a fetched [`OriginalMessage`] into the compact JSON returned by the
/// `gmail_read` MCP tool, with the body chosen by [`select_read_body`] and its
/// origin in `body_source`. Headers are included only when `include_headers`
/// is set. Kept pure (no I/O) so the shaping is unit-testable.
fn build_read_result(
    original: &OriginalMessage,
    plain: Option<&str>,
    snippet: &str,
    use_html: bool,
    include_headers: bool,
) -> Value {
    let (body, source) = select_read_body(plain, original.body_html.as_deref(), snippet, use_html);

    let mut result = serde_json::Map::new();
    result.insert("message_id".to_string(), json!(original.message_id));
    if let Some(thread_id) = &original.thread_id {
        result.insert("thread_id".to_string(), json!(thread_id));
    }
    if include_headers {
        result.insert("from".to_string(), json!(original.from.to_string()));
        result.insert(
            "to".to_string(),
            json!(original
                .to
                .iter()
                .map(|m| m.to_string())
                .collect::<Vec<_>>()),
        );
        if let Some(cc) = &original.cc {
            result.insert(
                "cc".to_string(),
                json!(cc.iter().map(|m| m.to_string()).collect::<Vec<_>>()),
            );
        }
        result.insert("subject".to_string(), json!(original.subject));
        if let Some(date) = &original.date {
            result.insert("date".to_string(), json!(date));
        }
    }
    result.insert("body".to_string(), json!(body));
    result.insert("body_source".to_string(), json!(source));
    Value::Object(result)
}

/// The body `gmail_read` returns and where it came from (`text/plain`,
/// `text/html` or `snippet`).
///
/// Plain text is preferred, but not when it is empty or a stub much shorter
/// than the HTML alternative (some senders put a one-line placeholder in
/// text/plain and the real message, with its links, in text/html): then the
/// HTML is converted to text with [`html_to_text`]. With `use_html` the raw
/// HTML is returned when present. The snippet (about 200 characters, cut) is
/// only the last resort, and `body_source` says so.
fn select_read_body(
    plain: Option<&str>,
    html: Option<&str>,
    snippet: &str,
    use_html: bool,
) -> (String, &'static str) {
    let html = html.filter(|h| !h.trim().is_empty());
    let plain = plain.filter(|p| !p.trim().is_empty());
    if use_html {
        if let Some(h) = html {
            return (h.to_string(), "text/html");
        }
    }
    let html_text = html.map(html_to_text).filter(|t| !t.trim().is_empty());
    // The stub test compares visible text only: link targets appended by the
    // conversion (often long tracking URLs) do not make the HTML "richer".
    let html_visible = html.map(|h| html_to_text_inner(h, false));
    match (plain, html_text) {
        (Some(p), Some(h))
            if p.trim().chars().count() * 3
                < html_visible.as_deref().unwrap_or("").trim().chars().count() =>
        {
            (h, "text/html")
        }
        (Some(p), _) => (p.to_string(), "text/plain"),
        (None, Some(h)) => (h, "text/html"),
        (None, None) => (snippet.to_string(), "snippet"),
    }
}

/// Readable text from an HTML body: block elements and `<br>` become line
/// breaks, `<li>` a bullet, the contents of `<head>`, `<style>`, `<script>`
/// and `<title>` are dropped, link targets are kept as `text <url>` (or the
/// bare URL when the text is the URL), entities (named and numeric) are
/// decoded, and runs of blank lines are collapsed.
fn html_to_text(html: &str) -> String {
    html_to_text_inner(html, true)
}

/// [`html_to_text`], optionally without the link targets.
fn html_to_text_inner(html: &str, keep_links: bool) -> String {
    const BLOCK: &[&str] = &[
        "p",
        "div",
        "tr",
        "table",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "blockquote",
        "ul",
        "ol",
        "section",
        "article",
        "header",
        "footer",
        "pre",
        "hr",
    ];
    const SKIP: &[&str] = &["head", "title"];
    let mut out = String::with_capacity(html.len());
    let mut skip_depth = 0usize;
    let mut href_stack: Vec<(Option<String>, usize)> = Vec::new();
    let mut rest = html;
    let mut pre_depth = 0usize;
    while let Some(lt) = rest.find('<') {
        if skip_depth == 0 {
            push_text(&mut out, &rest[..lt], pre_depth > 0);
        }
        let after = &rest[lt + 1..];
        let Some(gt) = tag_end(after) else {
            if skip_depth == 0 {
                push_text(&mut out, &rest[lt..], pre_depth > 0);
            }
            rest = "";
            break;
        };
        let raw = &after[..gt];
        rest = &after[gt + 1..];
        if raw.starts_with("!--") {
            // A comment may contain '>'; skip to its real end.
            if let Some(end) = rest.find("-->") {
                if !raw.ends_with("--") {
                    rest = &rest[end + 3..];
                }
            }
            continue;
        }
        let closing = raw.starts_with('/');
        let body = raw.trim_start_matches('/').trim();
        let name: String = body
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        if !closing && matches!(name.as_str(), "script" | "style") && !body.ends_with('/') {
            // Raw text: a '<' inside (e.g. `a < b`) is not a tag, so jump to
            // the matching close tag instead of parsing the contents.
            let close = format!("</{name}");
            match rest.to_ascii_lowercase().find(&close) {
                Some(pos) => {
                    let after_close = &rest[pos..];
                    rest = after_close
                        .find('>')
                        .map_or("", |gt| &after_close[gt + 1..]);
                }
                None => rest = "",
            }
            continue;
        }
        if !closing && is_hidden_element(body) && !body.ends_with('/') && !name.is_empty() {
            // Hidden preview text or padding (display:none, hidden): skip the
            // element with its contents, counting nested elements of the same name.
            rest = skip_element(rest, &name);
            continue;
        }
        if SKIP.contains(&name.as_str()) {
            if closing {
                skip_depth = skip_depth.saturating_sub(1);
            } else if !body.ends_with('/') {
                skip_depth += 1;
            }
            continue;
        }
        if skip_depth > 0 {
            continue;
        }
        if name == "pre" {
            if closing {
                pre_depth = pre_depth.saturating_sub(1);
            } else {
                pre_depth += 1;
            }
        }
        match name.as_str() {
            "br" => out.push('\n'),
            "li" if !closing => out.push_str("\n- "),
            "td" | "th" if !closing => out.push(' '),
            // One line per table row: break after a row, not before it.
            "tr" if !closing => {}
            "a" if !closing && keep_links => href_stack.push((html_attr(body, "href"), out.len())),
            "a" => {
                if let Some((Some(href), start)) = href_stack.pop() {
                    let text = out[start..].trim().to_string();
                    let href = decode_html_entities(&href);
                    if !href.is_empty() && !href.starts_with('#') && text != href {
                        if text.is_empty() {
                            out.push_str(&href);
                        } else {
                            out.push_str(&format!(" <{href}>"));
                        }
                    }
                }
            }
            n if BLOCK.contains(&n) => out.push('\n'),
            _ => {}
        }
    }
    if skip_depth == 0 {
        push_text(&mut out, rest, pre_depth > 0);
    }
    collapse_blank_lines(&out)
}

/// Marks a line from `<pre>`, which [`collapse_blank_lines`] keeps verbatim.
const PRE_LINE: char = '\u{e000}';

/// Append decoded text; inside `<pre>` every line is marked so its indentation
/// and repeated spaces survive.
fn push_text(out: &mut String, text: &str, in_pre: bool) {
    let decoded = decode_html_entities(text);
    if !in_pre {
        out.push_str(&decoded);
        return;
    }
    for (i, line) in decoded.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push(PRE_LINE);
        out.push_str(line);
    }
}

/// The index of the `>` that ends a tag, ignoring any inside quoted attribute
/// values (`<a href="?q=a>b">`).
fn tag_end(after_lt: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (i, c) in after_lt.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '>') => return Some(i),
            _ => {}
        }
    }
    None
}

/// Whether a start tag hides its element (`style="display:none"` or the
/// `hidden` attribute), as mail does for preview text and padding.
fn is_hidden_element(tag: &str) -> bool {
    let style = html_attr(tag, "style")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .replace([' ', '\t'], "");
    style.contains("display:none")
        || tag
            .to_ascii_lowercase()
            .split_whitespace()
            .skip(1)
            .any(|a| a == "hidden" || a.starts_with("hidden=") || a == "hidden/")
}

/// The rest of the document after the element `name` that has just been
/// opened, counting nested elements of the same name.
fn skip_element<'a>(rest: &'a str, name: &str) -> &'a str {
    let lower = rest.to_ascii_lowercase();
    let open = format!("<{name}");
    let close = format!("</{name}");
    let mut depth = 1usize;
    let mut pos = 0usize;
    while depth > 0 {
        let next_open = lower[pos..].find(&open).map(|i| pos + i);
        let next_close = lower[pos..].find(&close).map(|i| pos + i);
        match (next_open, next_close) {
            (Some(o), Some(c)) if o < c => {
                // Only a real tag of that name (`<div` not `<divx`) counts.
                let after = lower[o + open.len()..].chars().next();
                if after.is_some_and(|ch| !ch.is_ascii_alphanumeric()) {
                    depth += 1;
                }
                pos = o + open.len();
            }
            (_, Some(c)) => {
                depth -= 1;
                pos = c + close.len();
            }
            _ => return "",
        }
    }
    let tail = &rest[pos..];
    tag_end(tail).map_or("", |gt| &tail[gt + 1..])
}

/// The value of attribute `name` in the inside of a start tag (`a href="x"`).
fn html_attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(pos) = lower[from..].find(name) {
        let at = from + pos;
        from = at + name.len();
        let before_ok = at == 0 || lower.as_bytes()[at - 1].is_ascii_whitespace();
        let rest = lower[from..].trim_start();
        if !before_ok || !rest.starts_with('=') {
            continue;
        }
        let value_start = tag.len() - rest.len() + 1;
        let value = tag[value_start..].trim_start();
        return Some(match value.chars().next() {
            Some(q @ ('"' | '\'')) => value[1..].split(q).next().unwrap_or("").to_string(),
            _ => value
                .split(|c: char| c.is_whitespace() || c == '>')
                .next()
                .unwrap_or("")
                .to_string(),
        });
    }
    None
}

/// Decode the common named entities and every numeric one (`&#39;`, `&#x27;`).
fn decode_html_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        let decoded = tail.find(';').filter(|&semi| semi <= 10).and_then(|semi| {
            let entity = &tail[1..semi];
            let ch = match named_entity(entity) {
                Some(c) => Some(c),
                None => entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                    .and_then(char::from_u32),
            };
            ch.map(|c| (c, semi))
        });
        match decoded {
            Some((c, semi)) => {
                out.push(c);
                rest = &tail[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The character of a named HTML entity: the markup ones and the named
/// entities common in mail (Latin-1 letters and symbols, typographic quotes
/// and dashes, arrows, a few currency and math signs). Others stay as written.
fn named_entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "ensp" => '\u{2002}',
        "emsp" => '\u{2003}',
        "thinsp" => '\u{2009}',
        "shy" => '\u{ad}',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "deg" => '°',
        "plusmn" => '±',
        "times" => '×',
        "divide" => '÷',
        "micro" => 'µ',
        "para" => '¶',
        "sect" => '§',
        "middot" => '·',
        "bull" => '•',
        "hellip" => '…',
        "ndash" => '–',
        "mdash" => '—',
        "lsquo" => '‘',
        "rsquo" => '’',
        "sbquo" => '‚',
        "ldquo" => '“',
        "rdquo" => '”',
        "bdquo" => '„',
        "laquo" => '«',
        "raquo" => '»',
        "lsaquo" => '‹',
        "rsaquo" => '›',
        "prime" => '′',
        "Prime" => '″',
        "dagger" => '†',
        "Dagger" => '‡',
        "permil" => '‰',
        "larr" => '←',
        "rarr" => '→',
        "uarr" => '↑',
        "darr" => '↓',
        "harr" => '↔',
        "euro" => '€',
        "pound" => '£',
        "yen" => '¥',
        "cent" => '¢',
        "curren" => '¤',
        "iexcl" => '¡',
        "iquest" => '¿',
        "ordf" => 'ª',
        "ordm" => 'º',
        "sup1" => '¹',
        "sup2" => '²',
        "sup3" => '³',
        "frac14" => '¼',
        "frac12" => '½',
        "frac34" => '¾',
        "szlig" => 'ß',
        "Agrave" => 'À',
        "Aacute" => 'Á',
        "Acirc" => 'Â',
        "Atilde" => 'Ã',
        "Auml" => 'Ä',
        "Aring" => 'Å',
        "AElig" => 'Æ',
        "Ccedil" => 'Ç',
        "Egrave" => 'È',
        "Eacute" => 'É',
        "Ecirc" => 'Ê',
        "Euml" => 'Ë',
        "Igrave" => 'Ì',
        "Iacute" => 'Í',
        "Icirc" => 'Î',
        "Iuml" => 'Ï',
        "Ntilde" => 'Ñ',
        "Ograve" => 'Ò',
        "Oacute" => 'Ó',
        "Ocirc" => 'Ô',
        "Otilde" => 'Õ',
        "Ouml" => 'Ö',
        "Oslash" => 'Ø',
        "Ugrave" => 'Ù',
        "Uacute" => 'Ú',
        "Ucirc" => 'Û',
        "Uuml" => 'Ü',
        "Yacute" => 'Ý',
        "agrave" => 'à',
        "aacute" => 'á',
        "acirc" => 'â',
        "atilde" => 'ã',
        "auml" => 'ä',
        "aring" => 'å',
        "aelig" => 'æ',
        "ccedil" => 'ç',
        "egrave" => 'è',
        "eacute" => 'é',
        "ecirc" => 'ê',
        "euml" => 'ë',
        "igrave" => 'ì',
        "iacute" => 'í',
        "icirc" => 'î',
        "iuml" => 'ï',
        "ntilde" => 'ñ',
        "ograve" => 'ò',
        "oacute" => 'ó',
        "ocirc" => 'ô',
        "otilde" => 'õ',
        "ouml" => 'ö',
        "oslash" => 'ø',
        "ugrave" => 'ù',
        "uacute" => 'ú',
        "ucirc" => 'û',
        "uuml" => 'ü',
        "yacute" => 'ý',
        "yuml" => 'ÿ',
        _ => return None,
    })
}

/// Trim trailing spaces, drop zero-width spaces and word joiners (not the
/// joiners U+200C/U+200D, which shape emoji and scripts), and keep at most one
/// blank line between paragraphs.
fn collapse_blank_lines(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        if let Some(pre) = line.strip_prefix(PRE_LINE) {
            out.push(pre.trim_end().to_string());
            continue;
        }
        let line: String = line
            .chars()
            .filter(|c| !matches!(c, '\u{200b}' | '\u{2060}' | '\u{feff}'))
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if line.is_empty() && out.last().is_none_or(|l| l.is_empty()) {
            continue;
        }
        out.push(line);
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    out.join("\n")
}

#[cfg(test)]
mod fork_tests {
    use super::*;

    fn identity(email: &str, is_default: bool) -> SendAsIdentity {
        SendAsIdentity {
            mailbox: Mailbox::parse(email),
            is_default,
        }
    }

    #[test]
    fn test_pick_reply_identity() {
        let ids = [
            identity("me@example.com", true),
            identity("x@example.com", false),
        ];
        let picked = |from: &str, to: &[&str], cc: &[&str]| {
            let original = OriginalMessage {
                from: Mailbox::parse(from),
                to: to.iter().map(|e| Mailbox::parse(e)).collect(),
                cc: if cc.is_empty() {
                    None
                } else {
                    Some(cc.iter().map(|e| Mailbox::parse(e)).collect())
                },
                ..Default::default()
            };
            pick_reply_identity(&original, &ids).map(|v| v[0].email.clone())
        };
        // Sent from the alias, addressed to the alias (To or CC): reply from it.
        assert_eq!(
            picked("x@example.com", &["b@example.com"], &[]).as_deref(),
            Some("x@example.com")
        );
        assert_eq!(
            picked("a@example.com", &["X@example.com"], &[]).as_deref(),
            Some("x@example.com")
        );
        assert_eq!(
            picked("a@example.com", &["b@example.com"], &["x@example.com"]).as_deref(),
            Some("x@example.com")
        );
        // The earliest match wins (From, then To, then CC), even when it is
        // the default identity.
        assert_eq!(picked("me@example.com", &["x@example.com"], &[]), None);
        assert_eq!(
            picked("a@example.com", &["me@example.com"], &["x@example.com"]),
            None
        );
        // Default identity or unrelated: let resolve_sender pick the default.
        assert_eq!(picked("a@example.com", &["me@example.com"], &[]), None);
        assert_eq!(picked("a@example.com", &["b@example.com"], &[]), None);
        // A single identity is never picked explicitly.
        let one = [identity("me@example.com", true)];
        let original = OriginalMessage {
            from: Mailbox::parse("me@example.com"),
            ..Default::default()
        };
        assert!(pick_reply_identity(&original, &one).is_none());
    }

    #[test]
    fn test_pending_alias_is_own_but_never_the_from() {
        let body = json!({ "sendAs": [
            { "sendAsEmail": "primary@example.com", "isDefault": true },
            { "sendAsEmail": "x@example.com", "verificationStatus": "accepted" },
            { "sendAsEmail": "pending@example.com", "verificationStatus": "pending" }
        ]});
        let all = parse_send_as_response(&body);
        let usable = parse_send_as_response(&usable_send_as(&body));
        let own: Vec<String> = all.iter().map(|i| i.mailbox.email.clone()).collect();
        // The user sent the original from the pending alias.
        let original = OriginalMessage {
            from: Mailbox::parse("pending@example.com"),
            to: vec![Mailbox::parse("bob@example.com")],
            ..Default::default()
        };
        // Not chosen as From (only usable identities are candidates).
        assert!(pick_reply_identity(&original, &usable).is_none());
        // Still the user's own: a self-reply goes to the original To.
        let (to, cc, _) = reply::reply_recipients(
            &original,
            true,
            None,
            None,
            Some("primary@example.com"),
            Some("primary@example.com"),
            &own,
        )
        .unwrap();
        let to: Vec<&str> = to.iter().map(|m| m.email.as_str()).collect();
        assert_eq!(to, vec!["bob@example.com"]);
        assert!(cc.is_empty());
    }

    #[test]
    fn test_usable_send_as_drops_pending_identities() {
        let body = json!({ "sendAs": [
            { "sendAsEmail": "me@example.com", "isDefault": true },
            { "sendAsEmail": "x@example.com", "verificationStatus": "accepted" },
            { "sendAsEmail": "p@example.com", "verificationStatus": "pending" }
        ]});
        let ids = parse_send_as_response(&usable_send_as(&body));
        let emails: Vec<&str> = ids.iter().map(|i| i.mailbox.email.as_str()).collect();
        assert_eq!(emails, vec!["me@example.com", "x@example.com"]);
    }

    // --- gmail_read body selection (upstream googleworkspace/cli#889) ---

    #[test]
    fn test_select_read_body_html_only_is_converted_not_snippet() {
        let (body, source) = select_read_body(
            None,
            Some("<p>Hello</p><p>See <a href=\"https://ex.com/r\">the report</a></p>"),
            "Hello See the rep",
            false,
        );
        assert_eq!(source, "text/html");
        assert_eq!(body, "Hello\n\nSee the report <https://ex.com/r>");
    }

    #[test]
    fn test_select_read_body_stub_plain_loses_to_rich_html() {
        let html = format!(
            "<div>{}</div><a href=\"https://ex.com/x\">open</a>",
            "word ".repeat(40)
        );
        let (body, source) = select_read_body(Some("View in browser."), Some(&html), "s", false);
        assert_eq!(source, "text/html");
        assert!(body.contains("open <https://ex.com/x>"));
    }

    #[test]
    fn test_select_read_body_keeps_substantial_plain() {
        let (body, source) = select_read_body(
            Some("Dear Bob,\nthe meeting moved to 3pm.\n"),
            Some("<p>Dear Bob,</p><p>the meeting moved to <b>3pm</b>.</p>"),
            "s",
            false,
        );
        assert_eq!(source, "text/plain");
        assert!(body.starts_with("Dear Bob,"));
    }

    #[test]
    fn test_select_read_body_falls_back_to_snippet_and_says_so() {
        assert_eq!(
            select_read_body(None, Some("  "), "snip", false),
            ("snip".to_string(), "snippet")
        );
        // use_html returns the raw HTML when present.
        assert_eq!(
            select_read_body(Some("p"), Some("<b>h</b>"), "s", true),
            ("<b>h</b>".to_string(), "text/html")
        );
    }

    #[test]
    fn test_html_to_text_entities_hidden_parts_and_lists() {
        let html = "<html><head><title>T</title><style>p{color:red}</style></head><body>\
            <script>var a = '<p>';</script><!-- c > d -->\
            <p>It&#39;s &amp; &#x41;&nbsp;b</p><ul><li>one</li><li>two</li></ul>\
            <a href='https://ex.com/a'>https://ex.com/a</a>\u{2060}<br>end</body></html>";
        assert_eq!(
            html_to_text(html),
            "It's & A b\n\n- one\n- two\nhttps://ex.com/a\nend"
        );
    }

    #[test]
    fn test_select_read_body_empty_plain_uses_real_snippet() {
        assert_eq!(
            select_read_body(Some("  \n"), None, "real snippet", false),
            ("real snippet".to_string(), "snippet")
        );
    }

    #[test]
    fn test_html_to_text_script_with_less_than_keeps_body() {
        let html = "<script>if (a < b) foo()</script><style>a>b{}</style><p>Message</p>";
        assert_eq!(html_to_text(html), "Message");
    }

    #[test]
    fn test_select_read_body_long_link_does_not_beat_short_plain() {
        let url = format!("https://track.example.com/{}", "x".repeat(200));
        let html = format!("<p>Meeting at <a href=\"{url}\">3pm</a></p>");
        let (body, source) = select_read_body(Some("Meeting at 3pm"), Some(&html), "s", false);
        assert_eq!(source, "text/plain");
        assert_eq!(body, "Meeting at 3pm");
    }

    #[test]
    fn test_html_to_text_named_entities_joiners_and_table_cells() {
        let html = "<p>Caf&eacute; &mdash; &copy; &euro;5 &unknown;</p>\
            <p>\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}</p>\
            <table><tr><th>Name</th><th>Price</th></tr><tr><td>Tea</td><td>3</td></tr></table>";
        assert_eq!(
            html_to_text(html),
            "Café — © €5 &unknown;\n\n\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\n\nName Price\nTea 3"
        );
    }

    #[test]
    fn test_html_to_text_quoted_gt_hidden_and_pre() {
        let html = "<a href=\"https://ex.com/?q=a>b\">search</a>\
            <div style=\"display: none; max-height:0\">preview <div>padding</div> more</div>\
            <span hidden>secret</span><p>Body</p>\
            <pre>def f():\n    return  1</pre>";
        assert_eq!(
            html_to_text(html),
            "search <https://ex.com/?q=a>b>\nBody\n\ndef f():\n    return  1"
        );
    }

    #[test]
    fn test_select_read_body_hidden_padding_does_not_beat_plain() {
        let html = format!(
            "<div style=\"display:none\">{}</div><p>Meeting at 3pm</p>",
            "&nbsp;preview ".repeat(100)
        );
        let (body, source) = select_read_body(Some("Meeting at 3pm"), Some(&html), "s", false);
        assert_eq!(source, "text/plain");
        assert_eq!(body, "Meeting at 3pm");
    }

    #[test]
    fn test_build_read_result_reports_body_source() {
        let original = OriginalMessage {
            message_id: "<m@example.com>".to_string(),
            from: Mailbox::parse("alice@example.com"),
            body_text: "snippet only".to_string(),
            body_html: Some("<p>full <b>html</b> body</p>".to_string()),
            ..Default::default()
        };
        let result = build_read_result(&original, None, "snippet only", false, false);
        assert_eq!(result["body"], "full html body");
        assert_eq!(result["body_source"], "text/html");
    }
}
