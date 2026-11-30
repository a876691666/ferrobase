//! Email message model and builder.
//!
//! Mirrors `tools/mailer.Message`: `from`/`to`/`cc`/`bcc` are RFC 5322
//! addresses with an optional display name, `headers` are arbitrary extra
//! headers and attachments carry raw bytes plus a MIME type.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::{JobsError, Result};

/// An email address with an optional display name (Go's `mail.Address`).
///
/// ```
/// use ferrobase_jobs::mailer::MailAddress;
///
/// let address = MailAddress::with_name("Support", "support@example.com");
/// assert_eq!(address.rfc5322(), "Support <support@example.com>");
///
/// let parsed = MailAddress::parse(r#""Acme, Inc." <hello@example.com>"#).unwrap();
/// assert_eq!(parsed.name, "Acme, Inc.");
/// assert_eq!(parsed.address, "hello@example.com");
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MailAddress {
    /// Display name (empty when the address is bare).
    pub name: String,
    /// The `local@domain` address.
    pub address: String,
}

impl MailAddress {
    /// Creates a bare address without a display name.
    pub fn new(address: impl Into<String>) -> Self {
        Self {
            name: String::new(),
            address: address.into(),
        }
    }

    /// Creates an address with a display name.
    pub fn with_name(name: impl Into<String>, address: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            address: address.into(),
        }
    }

    /// Parses `Name <address>` or a bare `address`.
    ///
    /// Returns `None` for empty or clearly malformed input.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        if value.is_empty() {
            return None;
        }

        if let Some(start) = value.rfind('<') {
            let end = value.rfind('>')?;
            if end <= start {
                return None;
            }
            let address = value[start + 1..end].trim();
            if address.is_empty() || !address.contains('@') {
                return None;
            }
            let name = value[..start].trim();
            let name = name
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
                .unwrap_or(name)
                .trim()
                .to_string();
            return Some(Self {
                name,
                address: address.to_string(),
            });
        }

        if !value.contains('@') {
            return None;
        }

        Some(Self::new(value))
    }

    /// Renders the address as RFC 5322 (`Name <address>`), quoting the display
    /// name when it contains characters that are not atoms.
    ///
    /// PocketBase's `mail.Address.String()` would also RFC 2047 encode non
    /// ASCII names; the quoted form used here is accepted by every SMTP server
    /// and only affects log/debug output, since the actual encoding is done by
    /// the mail transport.
    pub fn rfc5322(&self) -> String {
        let name = self.name.trim();
        if name.is_empty() {
            return self.address.clone();
        }

        let is_atom_phrase = name.chars().all(|ch| {
            ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '-' | '.' | '_' | '+' | '\'')
        });

        if is_atom_phrase {
            format!("{name} <{}>", self.address)
        } else {
            let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
            format!("\"{escaped}\" <{}>", self.address)
        }
    }

    /// The domain part of the address, used for generated `Message-ID`s.
    pub fn domain(&self) -> Option<&str> {
        self.address.rsplit_once('@').map(|(_, domain)| domain)
    }
}

impl From<&str> for MailAddress {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for MailAddress {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<(&str, &str)> for MailAddress {
    fn from((name, address): (&str, &str)) -> Self {
        Self::with_name(name, address)
    }
}

impl fmt::Display for MailAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.rfc5322())
    }
}

/// A file attached to a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// File name shown by the mail client.
    pub name: String,
    /// MIME type (defaults to `application/octet-stream`).
    pub content_type: String,
    /// Raw content.
    pub data: Vec<u8>,
}

impl Attachment {
    /// Creates an attachment with the generic binary MIME type.
    pub fn new(name: impl Into<String>, data: impl Into<Vec<u8>>) -> Self {
        Self {
            name: name.into(),
            content_type: "application/octet-stream".to_string(),
            data: data.into(),
        }
    }

    /// Overrides the MIME type.
    pub fn with_content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = content_type.into();
        self
    }
}

/// A generic email message (`tools/mailer.Message`).
///
/// Fields are public so hooks can mutate a message in place; the `with_*`
/// methods are a convenience for building one.
///
/// ```
/// use ferrobase_jobs::mailer::{Attachment, Message};
///
/// let message = Message::new()
///     .with_from(("Support", "support@example.com"))
///     .with_to("user@example.com")
///     .with_subject("Welcome")
///     .with_html("<p>Hello <b>there</b></p>")
///     .with_attachment(Attachment::new("readme.txt", "hi").with_content_type("text/plain"));
///
/// assert_eq!(message.to.len(), 1);
/// assert_eq!(message.subject, "Welcome");
/// ```
#[derive(Debug, Clone, Default)]
pub struct Message {
    /// Sender address.
    pub from: MailAddress,
    /// Primary recipients.
    pub to: Vec<MailAddress>,
    /// Carbon copy recipients.
    pub cc: Vec<MailAddress>,
    /// Blind carbon copy recipients (kept out of the encoded headers).
    pub bcc: Vec<MailAddress>,
    /// Subject line.
    pub subject: String,
    /// HTML body.
    pub html: String,
    /// Plain text body (generated from `html` when empty).
    pub text: String,
    /// Extra headers, in insertion-agnostic (sorted) order.
    pub headers: BTreeMap<String, String>,
    /// Regular attachments.
    pub attachments: Vec<Attachment>,
    /// Attachments referenced from the HTML body (`cid:`).
    pub inline_attachments: Vec<Attachment>,
}

impl Message {
    /// Creates an empty message.
    pub fn new() -> Self {
        Self::default()
    }

    /// Builder alias for [`Message::new`].
    pub fn builder() -> Self {
        Self::new()
    }

    /// Sets the sender.
    pub fn with_from(mut self, from: impl Into<MailAddress>) -> Self {
        self.from = from.into();
        self
    }

    /// Appends a `To` recipient.
    pub fn with_to(mut self, to: impl Into<MailAddress>) -> Self {
        self.to.push(to.into());
        self
    }

    /// Appends a `Cc` recipient.
    pub fn with_cc(mut self, cc: impl Into<MailAddress>) -> Self {
        self.cc.push(cc.into());
        self
    }

    /// Appends a `Bcc` recipient.
    pub fn with_bcc(mut self, bcc: impl Into<MailAddress>) -> Self {
        self.bcc.push(bcc.into());
        self
    }

    /// Sets the subject.
    pub fn with_subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = subject.into();
        self
    }

    /// Sets the HTML body.
    pub fn with_html(mut self, html: impl Into<String>) -> Self {
        self.html = html.into();
        self
    }

    /// Sets the plain text body.
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.text = text.into();
        self
    }

    /// Adds (or replaces) a custom header.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// Adds an attachment.
    pub fn with_attachment(mut self, attachment: Attachment) -> Self {
        self.attachments.push(attachment);
        self
    }

    /// Adds an inline attachment.
    pub fn with_inline_attachment(mut self, attachment: Attachment) -> Self {
        self.inline_attachments.push(attachment);
        self
    }

    /// All envelope recipients (`to` + `cc` + `bcc`).
    pub fn recipients(&self) -> Vec<&MailAddress> {
        self.to
            .iter()
            .chain(self.cc.iter())
            .chain(self.bcc.iter())
            .collect()
    }

    /// Returns `true` when the message has at least one envelope recipient.
    pub fn has_recipients(&self) -> bool {
        !self.to.is_empty() || !self.cc.is_empty() || !self.bcc.is_empty()
    }

    /// Returns the plain text body, generating one from the HTML body when
    /// [`Message::text`] is empty (PocketBase calls `html2Text` at send time).
    pub fn plain_text_body(&self) -> String {
        if !self.text.is_empty() {
            self.text.clone()
        } else {
            html_to_text(&self.html)
        }
    }

    /// Returns `true` when a `Message-ID` header was set explicitly.
    pub fn has_message_id(&self) -> bool {
        self.headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("message-id"))
    }

    /// Validates the header names/values before they reach the transport.
    ///
    /// Rejects CR/LF injection, empty names and names containing `:` or
    /// whitespace.
    pub fn validate_headers(&self) -> Result<()> {
        for (name, value) in &self.headers {
            if name.is_empty() || name.len() > 200 {
                return Err(JobsError::Mail(format!("invalid header name {name:?}")));
            }
            if !name
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b':' && byte != b'<' && byte != b'>')
            {
                return Err(JobsError::Mail(format!("invalid header name {name:?}")));
            }
            if value.contains('\r') || value.contains('\n') {
                return Err(JobsError::Mail(format!(
                    "invalid header value for {name:?}: CR/LF is not allowed"
                )));
            }
        }
        Ok(())
    }
}

/// Converts HTML to a rough plain text representation.
///
/// This is a small, dependency-free approximation of PocketBase's `html2Text`
/// helper (`tools/mailer/html2text.go`): `<script>`/`<style>` blocks are
/// dropped, block elements become line breaks, links are rendered as
/// `[text](href)` (so verification/reset/email-change URLs survive the
/// text/plain part), tags are stripped, the usual entities (plus numeric
/// references) are decoded and whitespace is normalized.
///
/// ```
/// use ferrobase_jobs::mailer::html_to_text;
///
/// assert_eq!(html_to_text("<p>Hello <b>world</b> &amp; friends</p>"), "Hello world & friends");
/// assert_eq!(html_to_text("<div>a</div><div>b</div>"), "a\nb");
/// ```
pub fn html_to_text(html: &str) -> String {
    let linked = replace_links(html);
    let without_scripts = strip_script_style(&linked);
    let mut text = String::with_capacity(without_scripts.len());
    let mut tag = String::new();
    let mut in_tag = false;

    for ch in without_scripts.chars() {
        match ch {
            '<' => {
                in_tag = true;
                tag.clear();
            }
            '>' if in_tag => {
                in_tag = false;
                append_tag_break(&tag, &mut text);
            }
            _ if in_tag => tag.push(ch),
            _ => text.push(ch),
        }
    }

    let decoded = decode_entities(&text);
    normalize_whitespace(&decoded)
}

/// Rewrites every `<a href="...">inner</a>` as `[inner](href)` like Go.
///
/// Nested tags inside the anchor are flattened with the plain-text converter;
/// an empty label becomes `LINK` and a missing href drops the parentheses.
fn replace_links(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut result = String::with_capacity(html.len());
    let mut cursor = 0usize;

    while let Some(open_start) = find_anchor_open(&lower, cursor) {
        result.push_str(&html[cursor..open_start]);

        let Some(open_end) = lower[open_start..].find('>') else {
            result.push_str(&html[open_start..]);
            return result;
        };
        let open_end = open_start + open_end;
        let attributes = &html[open_start + 2..open_end];
        let Some(close_offset) = lower[open_end..].find("</a") else {
            // Unterminated anchor: keep the original markup and let the tag
            // stripper drop it.
            result.push_str(&html[open_start..]);
            return result;
        };
        let close_start = open_end + close_offset;
        let inner = &html[open_end + 1..close_start];
        let label = plain_fragment(inner);

        result.push('[');
        result.push_str(if label.is_empty() { "LINK" } else { &label });
        result.push(']');
        if let Some(href) = href_attribute(attributes) {
            result.push('(');
            result.push_str(&href);
            result.push(')');
        }

        cursor = match lower[close_start..].find('>') {
            Some(end) => close_start + end + 1,
            None => return result,
        };
    }

    result.push_str(&html[cursor..]);
    result
}

/// Finds the next real `<a` element start (ignoring `<abbr>`, `<area>`...).
fn find_anchor_open(lower: &str, from: usize) -> Option<usize> {
    let mut cursor = from;
    while let Some(offset) = lower[cursor..].find("<a") {
        let start = cursor + offset;
        match lower.as_bytes().get(start + 2) {
            None | Some(b'>' | b' ' | b'\t' | b'\n' | b'\r') => return Some(start),
            _ => cursor = start + 2,
        }
    }
    None
}

/// Extracts the `href` value from an anchor's attribute string.
fn href_attribute(attributes: &str) -> Option<String> {
    let lower = attributes.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(offset) = lower[search_from..].find("href") {
        let start = search_from + offset + "href".len();
        let rest = &attributes[start..];
        let trimmed = rest.trim_start();
        if let Some(rest) = trimmed.strip_prefix('=') {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('"') {
                return rest.split('"').next().map(str::to_owned);
            }
            if let Some(rest) = rest.strip_prefix('\'') {
                return rest.split('\'').next().map(str::to_owned);
            }
            let value = rest
                .split(|ch: char| ch.is_whitespace() || ch == '>')
                .next()
                .unwrap_or_default();
            return Some(value.to_owned());
        }
        search_from = start;
    }
    None
}

/// Flattens a small HTML fragment to text (used for anchor labels).
fn plain_fragment(html: &str) -> String {
    let without_scripts = strip_script_style(html);
    let mut text = String::new();
    let mut tag = String::new();
    let mut in_tag = false;
    for ch in without_scripts.chars() {
        match ch {
            '<' => {
                in_tag = true;
                tag.clear();
            }
            '>' if in_tag => {
                in_tag = false;
                append_tag_break(&tag, &mut text);
            }
            _ if in_tag => tag.push(ch),
            _ => text.push(ch),
        }
    }
    normalize_whitespace(&decode_entities(&text))
}

/// Removes `<script>` and `<style>` blocks (case-insensitive).
fn strip_script_style(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut result = String::with_capacity(html.len());
    let mut cursor = 0usize;

    while cursor < html.len() {
        let rest = &lower[cursor..];
        let open = ["<script", "<style"]
            .iter()
            .filter_map(|needle| rest.find(needle).map(|index| (index, *needle)))
            .min_by_key(|(index, _)| *index);

        let Some((offset, needle)) = open else {
            result.push_str(&html[cursor..]);
            break;
        };

        result.push_str(&html[cursor..cursor + offset]);
        let content_start = cursor + offset;
        let closing = format!("</{}", &needle[1..]);
        match lower[content_start..].find(&closing) {
            Some(close_offset) => {
                let close_start = content_start + close_offset;
                match lower[close_start..].find('>') {
                    Some(tag_end) => cursor = close_start + tag_end + 1,
                    None => break,
                }
            }
            None => break,
        }
    }

    result
}

/// Appends the newline/prefix a tag implies in the text output.
fn append_tag_break(tag: &str, output: &mut String) {
    let trimmed = tag.trim();
    let closing = trimmed.starts_with('/');
    let name = trimmed
        .trim_start_matches('/')
        .split(|ch: char| ch.is_whitespace() || ch == '/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    match name.as_str() {
        "br" => output.push('\n'),
        "li" if !closing => {
            output.push('\n');
            output.push_str("- ");
        }
        // Closing list items need no separator: the next `<li>` opens a line.
        "li" => {}
        "p" | "div" | "section" | "article" | "tr" | "table" | "ul" | "ol" | "blockquote"
        | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            output.push('\n');
        }
        "td" | "th" => output.push(' '),
        _ => {}
    }
}

/// Decodes the common HTML entities and numeric character references.
fn decode_entities(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.char_indices().peekable();

    while let Some((index, ch)) = chars.next() {
        if ch != '&' {
            output.push(ch);
            continue;
        }

        // Look ahead for a terminating ';' within a reasonable distance.
        let rest = &input[index + 1..];
        let Some(end) = rest.find(';').filter(|end| *end <= 10) else {
            output.push(ch);
            continue;
        };
        let entity = &rest[..end];
        let replacement = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if entity.starts_with('#') => {
                entity[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };

        match replacement {
            Some(decoded) => {
                output.push(decoded);
                // Skip the entity characters (the `;` is skipped by the next
                // iteration consuming it intentionally).
                for _ in 0..end {
                    chars.next();
                }
                chars.next(); // consume ';'
            }
            None => output.push(ch),
        }
    }

    output
}

/// Collapses runs of spaces, trims lines and limits blank lines.
fn normalize_whitespace(input: &str) -> String {
    let mut lines: Vec<String> = Vec::new();

    for raw_line in input.split('\n') {
        let mut line = String::with_capacity(raw_line.len());
        let mut previous_was_space = false;

        for ch in raw_line.chars() {
            if ch == ' ' || ch == '\t' || ch == '\u{00a0}' {
                if !previous_was_space && !line.is_empty() {
                    line.push(' ');
                    previous_was_space = true;
                }
            } else if ch == '\r' {
                continue;
            } else {
                line.push(ch);
                previous_was_space = false;
            }
        }

        lines.push(line.trim_end().to_string());
    }

    let mut output = String::new();
    let mut blank_run = 0usize;
    for line in lines {
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
            if !output.is_empty() {
                output.push('\n');
            }
        } else {
            blank_run = 0;
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(&line);
        }
    }

    output.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_addresses_like_go_mail() {
        let bare = MailAddress::parse("support@example.com").unwrap();
        assert_eq!(bare.name, "");
        assert_eq!(bare.address, "support@example.com");
        assert_eq!(bare.rfc5322(), "support@example.com");

        let named = MailAddress::parse("Support <support@example.com>").unwrap();
        assert_eq!(named.name, "Support");
        assert_eq!(named.rfc5322(), "Support <support@example.com>");

        let quoted = MailAddress::parse("\"Acme, Inc.\" <hello@example.com>").unwrap();
        assert_eq!(quoted.name, "Acme, Inc.");
        assert_eq!(quoted.rfc5322(), "\"Acme, Inc.\" <hello@example.com>");

        assert!(MailAddress::parse("").is_none());
        assert!(MailAddress::parse("not-an-address").is_none());
        assert!(MailAddress::parse("Name <>").is_none());
    }

    #[test]
    fn message_builder_collects_recipients() {
        let message = Message::new()
            .with_from(("Support", "support@example.com"))
            .with_to("a@example.com")
            .with_cc("b@example.com")
            .with_bcc("c@example.com")
            .with_subject("Hi")
            .with_header("X-Custom", "value");

        assert_eq!(message.recipients().len(), 3);
        assert!(message.has_recipients());
        assert_eq!(message.headers.get("X-Custom").unwrap(), "value");
        assert!(!message.has_message_id());
    }

    #[test]
    fn rejects_header_injection() {
        let message = Message::new().with_header("X-Evil", "value\r\nBcc: victim@example.com");
        assert!(matches!(
            message.validate_headers(),
            Err(JobsError::Mail(_))
        ));

        let message = Message::new().with_header("X Bad", "value");
        assert!(message.validate_headers().is_err());

        let message = Message::new().with_header("X-Good", "value");
        assert!(message.validate_headers().is_ok());
    }

    #[test]
    fn html_to_text_matches_pocketbase_expectations() {
        assert_eq!(
            html_to_text("<p>Hello <b>world</b> &amp; friends</p>"),
            "Hello world & friends"
        );
        assert_eq!(html_to_text("one<br>two"), "one\ntwo");
        assert_eq!(html_to_text("<div>a</div><div>b</div>"), "a\nb");
        assert_eq!(
            html_to_text("<ul><li>one</li><li>two</li></ul>"),
            "- one\n- two"
        );
        assert_eq!(
            html_to_text("<style>p{color:red}</style><script>alert(1)</script><p>visible</p>"),
            "visible"
        );
        assert_eq!(html_to_text("&lt;tag&gt; &#65; &#x42;"), "<tag> A B");
        assert_eq!(html_to_text("   spaced     out   "), "spaced out");
    }

    #[test]
    fn plain_text_body_prefers_explicit_text() {
        let message = Message::new()
            .with_html("<p>html</p>")
            .with_text("explicit");
        assert_eq!(message.plain_text_body(), "explicit");

        let message = Message::new().with_html("<p>html only</p>");
        assert_eq!(message.plain_text_body(), "html only");
    }
}
