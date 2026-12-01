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

/// Converts HTML to the same plain-text representation as PocketBase.
///
/// This is a faithful port of Go's `tools/mailer/html2text.go`: it walks the
/// parsed HTML tree, collapses runs of whitespace, preserves the trailing
/// spaces PocketBase produces after block elements, formats links as
/// `[label](href)`, prefixes list items with `- ` and drops the contents of
/// `style`/`script`/`iframe`/`object`/`svg`/`img`/`button`/`form`/`textarea`/
/// `input`/`select`/`option`/`template` elements.
///
/// ```
/// use ferrobase_jobs::mailer::html_to_text;
///
/// assert_eq!(html_to_text("<p>Hello <b>world</b> &amp; friends</p>"), "Hello world & friends");
/// assert_eq!(html_to_text("<div>a</div><div>b</div>"), "a\nb");
/// ```
pub fn html_to_text(html: &str) -> String {
    let document = parse_html(html);
    let mut builder = String::with_capacity(html.len());
    let mut can_add_new_line = false;
    walk_html(&document, &mut builder, &mut can_add_new_line);
    builder.trim().to_string()
}

/// A minimal HTML node tree (only what the text conversion needs).
enum HtmlNode {
    Text(String),
    Element {
        name: String,
        attributes: Vec<(String, String)>,
        children: Vec<HtmlNode>,
    },
}

/// Elements whose contents Go's html2text skips entirely.
const TAGS_TO_SKIP: &[&str] = &[
    "style", "script", "iframe", "applet", "object", "svg", "img", "button", "form", "textarea",
    "input", "select", "option", "template",
];

/// Elements that do not force a line break when text precedes them.
const INLINE_TAGS: &[&str] = &[
    "a", "span", "small", "strike", "strong", "sub", "sup", "em", "b", "u", "i",
];

/// HTML void elements (`<br>`, `<meta>` ...): never pushed on the open stack.
const VOID_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

/// Walks the parsed tree exactly like Go's recursive `html2text` visitor.
fn walk_html(node: &HtmlNode, active: &mut String, can_add_new_line: &mut bool) {
    match node {
        HtmlNode::Text(text) => {
            let collapsed = collapse_whitespace(text);
            let trimmed = if *can_add_new_line {
                collapsed.as_str()
            } else {
                collapsed.trim_start_matches(' ')
            };
            if !trimmed.is_empty() {
                active.push_str(trimmed);
                *can_add_new_line = true;
            }
        }
        HtmlNode::Element {
            name,
            attributes,
            children,
        } => {
            let is_link = name == "a";
            let mut link = String::new();
            let target: &mut String = if is_link { &mut link } else { active };

            if name == "br" || (*can_add_new_line && !INLINE_TAGS.contains(&name.as_str())) {
                target.push('\n');
                *can_add_new_line = false;
            }
            if name == "li" {
                target.push_str("- ");
            }

            for child in children {
                if let HtmlNode::Element { name, .. } = child
                    && TAGS_TO_SKIP.contains(&name.as_str())
                {
                    continue;
                }
                walk_html(child, target, can_add_new_line);
            }

            if is_link {
                let label = link.trim();
                active.push('[');
                active.push_str(if label.is_empty() { "LINK" } else { label });
                active.push(']');
                if let Some((_, href)) =
                    attributes.iter().find(|(attribute, _)| attribute == "href")
                    && !href.is_empty()
                {
                    active.push('(');
                    active.push_str(href);
                    active.push(')');
                }
            }
        }
    }
}

/// Collapses every run of HTML whitespace into a single space (Go's `\s+`).
fn collapse_whitespace(value: &str) -> String {
    let mut collapsed = String::with_capacity(value.len());
    let mut in_whitespace = false;
    for ch in value.chars() {
        if matches!(ch, ' ' | '\t' | '\n' | '\x0c' | '\r') {
            if !in_whitespace {
                collapsed.push(' ');
                in_whitespace = true;
            }
        } else {
            collapsed.push(ch);
            in_whitespace = false;
        }
    }
    collapsed
}

/// Parses the HTML subset used by PocketBase's mail templates.
///
/// PocketBase parses mails with `golang.org/x/net/html`; this parser builds the
/// same shape for well-formed documents (templates, user-provided bodies with
/// balanced tags and the usual void elements). Comments and doctypes are
/// dropped, entities are decoded in text and attribute values, and tag/attribute
/// names are lowercased, mirroring the HTML tokenizer.
fn parse_html(input: &str) -> HtmlNode {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let bytes = normalized.as_bytes();
    let root = HtmlNode::Element {
        name: "#document".to_string(),
        attributes: Vec::new(),
        children: Vec::new(),
    };
    let mut stack: Vec<HtmlNode> = vec![root];
    let mut cursor = 0usize;

    while cursor < bytes.len() {
        if bytes[cursor] != b'<' {
            let end = find_byte(bytes, cursor, b'<').unwrap_or(bytes.len());
            let text = decode_entities(&normalized[cursor..end]);
            if !text.is_empty() {
                push_child(&mut stack, HtmlNode::Text(text));
            }
            cursor = end;
            continue;
        }

        if bytes[cursor..].starts_with(b"<!--") {
            cursor = find_sequence(bytes, cursor + 4, b"-->")
                .map(|end| end + 3)
                .unwrap_or(bytes.len());
            continue;
        }
        if bytes[cursor..].starts_with(b"<!") || bytes[cursor..].starts_with(b"<?") {
            cursor = find_byte(bytes, cursor + 2, b'>')
                .map(|end| end + 1)
                .unwrap_or(bytes.len());
            continue;
        }
        if bytes[cursor..].starts_with(b"</") {
            let Some(close) = find_byte(bytes, cursor + 2, b'>') else {
                break;
            };
            let name = normalized[cursor + 2..close]
                .trim()
                .trim_end_matches('/')
                .to_ascii_lowercase();
            close_element(&mut stack, &name);
            cursor = close + 1;
            continue;
        }

        let Some(tag_end) = find_tag_end(bytes, cursor + 1) else {
            break;
        };
        let raw = &normalized[cursor + 1..tag_end];
        let self_closing = raw.trim_end().ends_with('/');
        let raw = raw.trim_end().trim_end_matches('/');
        let (name, attributes) = parse_tag(raw);
        if name.is_empty() {
            cursor = tag_end + 1;
            continue;
        }

        let element = HtmlNode::Element {
            name: name.clone(),
            attributes,
            children: Vec::new(),
        };
        push_child(&mut stack, element);
        if !self_closing && !VOID_TAGS.contains(&name.as_str()) {
            // The element was just pushed; take it back out of its parent and
            // put it on the open-element stack.
            if let Some(HtmlNode::Element { children, .. }) = stack.last_mut()
                && let Some(HtmlNode::Element {
                    name, attributes, ..
                }) = children.pop()
            {
                stack.push(HtmlNode::Element {
                    name,
                    attributes,
                    children: Vec::new(),
                });
            }
        }
        cursor = tag_end + 1;
    }

    while stack.len() > 1 {
        let node = stack.pop().unwrap();
        push_child(&mut stack, node);
    }
    stack.pop().unwrap()
}

fn push_child(stack: &mut [HtmlNode], node: HtmlNode) {
    if let Some(HtmlNode::Element { children, .. }) = stack.last_mut() {
        children.push(node);
    }
}

fn close_element(stack: &mut Vec<HtmlNode>, name: &str) {
    let Some(index) = stack
        .iter()
        .rposition(|node| matches!(node, HtmlNode::Element { name: open, .. } if open == name))
    else {
        return;
    };
    while stack.len() > index {
        let node = stack.pop().unwrap();
        push_child(stack, node);
    }
}

fn find_byte(bytes: &[u8], from: usize, needle: u8) -> Option<usize> {
    bytes[from..]
        .iter()
        .position(|byte| *byte == needle)
        .map(|offset| from + offset)
}

fn find_sequence(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from > bytes.len() {
        return None;
    }
    bytes[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| from + offset)
}

/// Finds the closing `>` of a tag, skipping quoted attribute values.
fn find_tag_end(bytes: &[u8], from: usize) -> Option<usize> {
    let mut index = from;
    let mut quote = None;
    while index < bytes.len() {
        let byte = bytes[index];
        match quote {
            Some(active) if byte == active => quote = None,
            Some(_) => {}
            None if byte == b'"' || byte == b'\'' => quote = Some(byte),
            None if byte == b'>' => return Some(index),
            None => {}
        }
        index += 1;
    }
    None
}

/// Splits the inside of an opening tag into its lowercased name and attributes.
fn parse_tag(raw: &str) -> (String, Vec<(String, String)>) {
    let raw = raw.trim_start();
    let name_end = raw
        .find(|ch: char| ch.is_ascii_whitespace() || ch == '/' || ch == '>')
        .unwrap_or(raw.len());
    let name = raw[..name_end].to_ascii_lowercase();
    let mut attributes = Vec::new();
    let mut rest = raw[name_end..].trim_start();

    while !rest.is_empty() {
        if rest.starts_with('/') {
            break;
        }
        let attribute_end = rest
            .find(|ch: char| ch.is_ascii_whitespace() || ch == '=' || ch == '/')
            .unwrap_or(rest.len());
        if attribute_end == 0 {
            break;
        }
        let attribute = rest[..attribute_end].to_ascii_lowercase();
        rest = rest[attribute_end..].trim_start();
        let mut value = String::new();
        if let Some(after_equal) = rest.strip_prefix('=') {
            rest = after_equal.trim_start();
            if let Some(stripped) = rest.strip_prefix('"') {
                let end = stripped.find('"').unwrap_or(stripped.len());
                value = decode_entities(&stripped[..end]);
                rest = stripped[end..].strip_prefix('"').unwrap_or("").trim_start();
            } else if let Some(stripped) = rest.strip_prefix('\'') {
                let end = stripped.find('\'').unwrap_or(stripped.len());
                value = decode_entities(&stripped[..end]);
                rest = stripped[end..]
                    .strip_prefix('\'')
                    .unwrap_or("")
                    .trim_start();
            } else {
                let end = rest
                    .find(|ch: char| ch.is_ascii_whitespace() || ch == '/')
                    .unwrap_or(rest.len());
                value = decode_entities(&rest[..end]);
                rest = rest[end..].trim_start();
            }
        }
        attributes.push((attribute, value));
    }

    (name, attributes)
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
