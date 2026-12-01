//! Byte-compatible MIME serialization for [`Message`].
//!
//! PocketBase builds its mails with `mailyak` and Go's `mime/multipart` +
//! `mime/quotedprintable` writers. This module reproduces that output byte for
//! byte (boundaries, header order, quoted-printable wrapping and the
//! `multipart/mixed` → `multipart/alternative` nesting) so a Ferrobase message
//! is indistinguishable from a PocketBase one on the wire:
//!
//! ```text
//! From: Support <support@example.com>
//! MIME-Version: 1.0
//! Date: Tue, 01 Dec 2026 07:35:51 +0800
//! Subject: Verify your Acme email
//! To: user@example.com
//! Message-ID: <I3eNfeGK55Mta5g@example.com>
//! Content-Type: multipart/mixed;
//!     boundary="…"; charset=UTF-8
//!
//! --…
//! Content-Type: multipart/alternative;
//!     boundary="…"
//!
//! --…
//! Content-Transfer-Encoding: quoted-printable
//! Content-Type: text/plain; charset=UTF-8
//!
//! Hello,=20
//! …
//! --…--
//!
//! --…--
//! ```
//!
//! The only values that differ between two otherwise identical sends are the
//! random boundaries, the `Date` and the generated `Message-ID`, exactly like
//! two PocketBase sends differ from each other.

use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use chrono::Local;

use crate::error::{JobsError, Result};
use crate::mailer::message::{Attachment, MailAddress, Message};

/// Go's `mime/quotedprintable` line budget (`lineMaxLen`).
const QP_LINE_MAX_LEN: usize = 76;
/// `mailyak` wraps base64 attachment data every 60 characters.
const ATTACHMENT_LINE_MAX_LEN: usize = 60;
/// Go's `security.defaultRandomAlphabet` (used for 15-char `Message-ID`s).
const MESSAGE_ID_ALPHABET: &[u8] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Serializes `message` exactly like PocketBase/mailyak.
///
/// Performs no I/O and never opens a connection.
pub(crate) fn build(message: &Message) -> Result<Vec<u8>> {
    message.validate_headers()?;

    if message.from.address.trim().is_empty() {
        return Err(JobsError::Mail(
            "message From address is required".to_string(),
        ));
    }
    if !message.has_recipients() {
        return Err(JobsError::Mail(
            "message must have at least one recipient".to_string(),
        ));
    }
    let from = parse_email(&message.from)?;
    let to = message
        .to
        .iter()
        .map(parse_address)
        .collect::<Result<Vec<_>>>()?;
    let cc = message
        .cc
        .iter()
        .map(parse_address)
        .collect::<Result<Vec<_>>>()?;

    let mixed_boundary = random_boundary();
    let alternative_boundary = random_boundary();

    let plain = message.plain_text_body();
    let html = message.html.as_str();
    let has_body = !plain.is_empty() || !html.is_empty();
    let attachments: Vec<(&Attachment, bool)> = message
        .attachments
        .iter()
        .map(|attachment| (attachment, false))
        .chain(
            message
                .inline_attachments
                .iter()
                .map(|attachment| (attachment, true)),
        )
        .collect();
    let has_attachments = !attachments.is_empty();

    let mut out = Vec::with_capacity(4096);

    // --- top level headers (mailyak's writeHeaders order) ------------------
    push(&mut out, "From: ");
    if !message.from.name.trim().is_empty() {
        // mailyak writes the configured display name verbatim.
        push(&mut out, message.from.name.trim());
        push(&mut out, " <");
        push(&mut out, &from);
        push(&mut out, ">");
    } else {
        push(&mut out, &from);
    }
    push(&mut out, CRLF);
    push(&mut out, "MIME-Version: 1.0");
    push(&mut out, CRLF);
    push(&mut out, "Date: ");
    push(&mut out, &local_rfc1123z());
    push(&mut out, CRLF);
    push(&mut out, "Subject: ");
    push(&mut out, &message.subject);
    push(&mut out, CRLF);
    if !to.is_empty() {
        push(&mut out, "To: ");
        push(&mut out, &to.join(","));
        push(&mut out, CRLF);
    }
    if !cc.is_empty() {
        push(&mut out, "CC: ");
        push(&mut out, &cc.join(","));
        push(&mut out, CRLF);
    }
    // Custom headers (Message-ID included when the caller set one).
    for (name, value) in &message.headers {
        push(&mut out, name);
        push(&mut out, ": ");
        push(&mut out, value);
        push(&mut out, CRLF);
    }
    // PocketBase adds `<random@from-domain>` when no Message-ID was supplied,
    // but only when `strings.Split(From.Address, "@")` has exactly two parts.
    let from_parts: Vec<&str> = message.from.address.split('@').collect();
    if !message.has_message_id() && from_parts.len() == 2 {
        push(&mut out, "Message-ID: <");
        push(&mut out, &random_alnum(15));
        push(&mut out, "@");
        push(&mut out, from_parts[1]);
        push(&mut out, ">");
        push(&mut out, CRLF);
    }

    if !has_body && !has_attachments {
        // mailyak writes just the blank line separating headers from body.
        push(&mut out, CRLF);
        return Ok(out);
    }

    push(&mut out, "Content-Type: multipart/mixed;");
    push(&mut out, CRLF);
    push(&mut out, "\tboundary=\"");
    push(&mut out, &mixed_boundary);
    push(&mut out, "\"; charset=UTF-8");
    push(&mut out, CRLF);
    push(&mut out, CRLF);

    if has_body {
        // First part of the mixed container.
        push(&mut out, "--");
        push(&mut out, &mixed_boundary);
        push(&mut out, CRLF);
        push(&mut out, "Content-Type: multipart/alternative;");
        push(&mut out, CRLF);
        push(&mut out, "\tboundary=\"");
        push(&mut out, &alternative_boundary);
        push(&mut out, "\"");
        push(&mut out, CRLF);
        push(&mut out, CRLF);

        let mut has_part = false;
        if !plain.is_empty() {
            write_quoted_printable_part(
                &mut out,
                &alternative_boundary,
                "text/plain",
                plain.as_bytes(),
            );
            has_part = true;
        }
        if !html.is_empty() {
            // `multipart.Writer.CreatePart` prefixes every part after the
            // first with a CRLF before its boundary.
            if has_part {
                push(&mut out, CRLF);
            }
            write_quoted_printable_part(
                &mut out,
                &alternative_boundary,
                "text/html",
                html.as_bytes(),
            );
        }

        // Nested multipart close.
        push(&mut out, CRLF);
        push(&mut out, "--");
        push(&mut out, &alternative_boundary);
        push(&mut out, "--");
        push(&mut out, CRLF);
    }

    for (index, (attachment, inline)) in attachments.iter().enumerate() {
        // `multipart.Writer` prefixes every part after the first with a CRLF.
        if has_body || index > 0 {
            push(&mut out, CRLF);
        }
        push(&mut out, "--");
        push(&mut out, &mixed_boundary);
        push(&mut out, CRLF);
        write_attachment(&mut out, attachment, *inline);
    }

    // Outer multipart close.
    push(&mut out, CRLF);
    push(&mut out, "--");
    push(&mut out, &mixed_boundary);
    push(&mut out, "--");
    push(&mut out, CRLF);

    Ok(out)
}

const CRLF: &str = "\r\n";

fn push(out: &mut Vec<u8>, value: &str) {
    out.extend_from_slice(value.as_bytes());
}

/// Validates an address and returns its bare `local@domain` form.
fn parse_email(address: &MailAddress) -> Result<String> {
    let email = address
        .address
        .trim()
        .parse::<lettre::Address>()
        .map_err(|err| {
            JobsError::Mail(format!(
                "invalid email address {:?}: {err}",
                address.address
            ))
        })?;
    Ok(email.to_string())
}

/// Renders an address the way Go's `mail.Address.String()` does for the header
/// values mailyak joins (`addressesToStrings(..., true)`).
fn parse_address(address: &MailAddress) -> Result<String> {
    let email = parse_email(address)?;
    if address.name.trim().is_empty() {
        return Ok(email);
    }
    Ok(format!(
        "{} <{}>",
        quote_display_name(address.name.trim()),
        email
    ))
}

/// Quotes a display name only when it is not a plain RFC 5322 atom phrase.
fn quote_display_name(name: &str) -> String {
    let is_atom_phrase = name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '-' | '.' | '_' | '+' | '\''));
    if is_atom_phrase {
        return name.to_string();
    }
    let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// `time.RFC1123Z` (`Mon, 02 Jan 2006 15:04:05 -0700`) in the local zone.
fn local_rfc1123z() -> String {
    Local::now().format("%a, %d %b %Y %H:%M:%S %z").to_string()
}

fn write_quoted_printable_part(out: &mut Vec<u8>, boundary: &str, content_type: &str, body: &[u8]) {
    push(out, "--");
    push(out, boundary);
    push(out, CRLF);
    // textproto.MIMEHeader.Write sorts header names: Transfer-Encoding < Type.
    push(out, "Content-Transfer-Encoding: quoted-printable");
    push(out, CRLF);
    push(out, "Content-Type: ");
    push(out, content_type);
    push(out, "; charset=UTF-8");
    push(out, CRLF);
    push(out, CRLF);
    out.extend_from_slice(&quoted_printable(body));
}

fn write_attachment(out: &mut Vec<u8>, attachment: &Attachment, inline: bool) {
    let filename = go_quote(&attachment.name);
    // mailyak embeds LF + TAB inside the header values (not CRLF).
    push(out, "Content-Disposition: ");
    push(out, if inline { "inline" } else { "attachment" });
    push(out, ";\n\tfilename=");
    push(out, &filename);
    push(out, "; name=");
    push(out, &filename);
    push(out, CRLF);
    push(out, "Content-ID: <");
    push(out, &attachment.name);
    push(out, ">");
    push(out, CRLF);
    push(out, "Content-Transfer-Encoding: base64");
    push(out, CRLF);
    push(out, "Content-Type: ");
    push(out, &attachment.content_type);
    push(out, ";\n\tfilename=");
    push(out, &filename);
    push(out, "; name=");
    push(out, &filename);
    push(out, CRLF);
    push(out, CRLF);

    let encoded = base64::engine::general_purpose::STANDARD.encode(&attachment.data);
    for line in encoded.as_bytes().chunks(ATTACHMENT_LINE_MAX_LEN) {
        out.extend_from_slice(line);
        if line.len() == ATTACHMENT_LINE_MAX_LEN {
            push(out, CRLF);
        }
    }
}

/// Go's `fmt %q` for the ASCII values used by attachment file names.
fn go_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for ch in value.chars() {
        match ch {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

// ---------------------------------------------------------------------------
// quoted-printable (Go's mime/quotedprintable.Writer, non-binary mode)
// ---------------------------------------------------------------------------

fn quoted_printable(body: &[u8]) -> Vec<u8> {
    let mut writer = QuotedPrintable {
        line: Vec::with_capacity(QP_LINE_MAX_LEN + 2),
        out: Vec::with_capacity(body.len() + body.len() / 8 + 16),
        cr: false,
    };
    writer.write(body);
    writer.close();
    writer.out
}

struct QuotedPrintable {
    line: Vec<u8>,
    out: Vec<u8>,
    cr: bool,
}

impl QuotedPrintable {
    fn write(&mut self, body: &[u8]) {
        for &byte in body {
            match byte {
                b'\r' => {
                    self.cr = true;
                    self.check_last_byte();
                    self.insert_crlf();
                }
                b'\n' => {
                    if self.cr {
                        self.cr = false;
                        continue;
                    }
                    self.check_last_byte();
                    self.insert_crlf();
                }
                b' ' | b'\t' => self.push_literal(byte),
                _ if (b'!'..=b'~').contains(&byte) && byte != b'=' => {
                    self.push_literal(byte);
                }
                _ => self.encode(byte),
            }
        }
    }

    /// Appends a byte that can be emitted verbatim, soft-wrapping at column 75.
    fn push_literal(&mut self, byte: u8) {
        if self.line.len() == QP_LINE_MAX_LEN - 1 {
            self.insert_soft_line_break();
        }
        self.line.push(byte);
        self.cr = false;
    }

    fn close(&mut self) {
        self.check_last_byte();
        self.flush();
    }

    fn encode(&mut self, byte: u8) {
        if QP_LINE_MAX_LEN - 1 - self.line.len() < 3 {
            self.insert_soft_line_break();
        }
        self.line.push(b'=');
        self.line.push(hex_upper(byte >> 4));
        self.line.push(hex_upper(byte & 0x0f));
    }

    fn check_last_byte(&mut self) {
        let Some(&last) = self.line.last() else {
            return;
        };
        if last == b' ' || last == b'\t' {
            self.line.pop();
            self.encode(last);
        }
    }

    fn insert_soft_line_break(&mut self) {
        self.line.push(b'=');
        self.insert_crlf();
    }

    fn insert_crlf(&mut self) {
        self.line.extend_from_slice(CRLF.as_bytes());
        self.flush();
    }

    fn flush(&mut self) {
        self.out.extend_from_slice(&self.line);
        self.line.clear();
    }
}

fn hex_upper(nibble: u8) -> u8 {
    if nibble < 10 {
        b'0' + nibble
    } else {
        b'A' + (nibble - 10)
    }
}

// ---------------------------------------------------------------------------
// random tokens
// ---------------------------------------------------------------------------

/// A `mailyak` boundary: 30 random bytes hex encoded (60 characters).
fn random_boundary() -> String {
    let mut token = String::with_capacity(60);
    for byte in random_bytes(30) {
        let _ = write!(token, "{byte:02x}");
    }
    token
}

/// Go's `security.PseudorandomString(15)` alphabet (`[A-Za-z0-9]`).
fn random_alnum(length: usize) -> String {
    let mut token = String::with_capacity(length);
    let mut state = seed();
    for _ in 0..length {
        let value = split_mix64(&mut state);
        token.push(char::from(
            MESSAGE_ID_ALPHABET[(value % MESSAGE_ID_ALPHABET.len() as u64) as usize],
        ));
    }
    token
}

fn random_bytes(length: usize) -> Vec<u8> {
    let mut state = seed();
    let mut bytes = Vec::with_capacity(length);
    while bytes.len() < length {
        bytes.extend_from_slice(&split_mix64(&mut state).to_le_bytes());
    }
    bytes.truncate(length);
    bytes
}

fn seed() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let counter = COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    let stack = &nanos as *const u64 as u64;
    nanos ^ counter ^ stack.rotate_left(17) ^ (std::process::id() as u64).rotate_left(32)
}

fn split_mix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut value = *state;
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain_message() -> Message {
        Message::new()
            .with_from(("Support", "support@example.com"))
            .with_to("user@example.com")
            .with_subject("Verify your Acme email")
            .with_html("<!DOCTYPE html>\n<html><body><p>Hello</p></body></html>\n")
    }

    fn render(message: &Message) -> String {
        String::from_utf8(build(message).unwrap()).unwrap()
    }

    #[test]
    fn writes_mailyak_header_order_and_nesting() {
        let text = render(&plain_message());
        let headers: Vec<&str> = text.lines().take_while(|line| !line.is_empty()).collect();
        assert_eq!(headers[0], "From: Support <support@example.com>");
        assert_eq!(headers[1], "MIME-Version: 1.0");
        assert!(headers[2].starts_with("Date: "), "{:?}", headers[2]);
        assert_eq!(headers[3], "Subject: Verify your Acme email");
        assert_eq!(headers[4], "To: user@example.com");
        assert!(headers[5].starts_with("Message-ID: <"), "{:?}", headers[5]);
        assert!(
            headers[6].starts_with("Content-Type: multipart/mixed;"),
            "{:?}",
            headers[6]
        );
        assert!(text.contains("Content-Type: multipart/alternative;"));
        assert!(text.contains("Content-Type: text/plain; charset=UTF-8"));
        assert!(text.contains("Content-Type: text/html; charset=UTF-8"));
        // Both MIME parts must start at a line boundary.
        assert!(
            text.contains("\r\n--") && !text.contains("team--"),
            "{text}"
        );
        // The generated Message-ID uses the From domain and Go's alphabet.
        let message_id = headers[5]
            .strip_prefix("Message-ID: <")
            .and_then(|rest| rest.strip_suffix("@example.com>"))
            .unwrap();
        assert_eq!(message_id.len(), 15);
        assert!(
            message_id
                .bytes()
                .all(|byte| MESSAGE_ID_ALPHABET.contains(&byte))
        );
    }

    #[test]
    fn quoted_printable_matches_go_encoding() {
        // Go encodes a trailing space before the line break and wraps at 76.
        assert_eq!(quoted_printable(b"Hello, \nThanks,\nAcme team"), {
            let mut expected = b"Hello,=20\r\nThanks,\r\nAcme team".to_vec();
            expected.shrink_to_fit();
            expected
        });

        assert_eq!(
            quoted_printable("a=b\né\n".as_bytes()),
            b"a=3Db\r\n=C3=A9\r\n".to_vec()
        );

        let long = "a".repeat(80);
        let encoded = String::from_utf8(quoted_printable(long.as_bytes())).unwrap();
        let lines: Vec<&str> = encoded.split("\r\n").collect();
        // Go fills 75 characters and appends the soft-break `=`.
        assert_eq!(lines[0].len(), 76);
        assert!(lines[0].ends_with('='));
        assert_eq!(lines[1].len(), 5);
    }

    #[test]
    fn single_plain_text_message_still_uses_multipart_mixed() {
        let message = Message::new()
            .with_from("support@example.com")
            .with_to("user@example.com")
            .with_subject("Hi")
            .with_text("hello");
        let text = render(&message);
        assert!(text.contains("multipart/mixed"));
        assert!(text.contains("multipart/alternative"));
        assert!(!text.contains("text/html"));
        assert!(text.contains("\r\n\r\nhello\r\n--"));
    }

    #[test]
    fn attachment_parts_match_mailyak_layout() {
        let message = plain_message().with_attachment(
            Attachment::new("readme.txt", b"hello".to_vec()).with_content_type("text/plain"),
        );
        let text = render(&message);
        assert!(
            text.contains(
                "Content-Disposition: attachment;\n\tfilename=\"readme.txt\"; name=\"readme.txt\""
            ),
            "{text}"
        );
        assert!(text.contains("Content-ID: <readme.txt>"));
        assert!(text.contains("Content-Transfer-Encoding: base64"));
        assert!(
            text.contains(
                "Content-Type: text/plain;\n\tfilename=\"readme.txt\"; name=\"readme.txt\""
            )
        );
        assert!(text.contains("aGVsbG8="));
    }

    #[test]
    fn keeps_explicit_message_id() {
        let text = render(&plain_message().with_header("Message-ID", "<explicit@example.com>"));
        assert!(text.contains("Message-ID: <explicit@example.com>"));
        assert_eq!(text.matches("Message-ID").count(), 1);
    }
}
