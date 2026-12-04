// id: spec-platform-mailer-001
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/tools/mailer/smtp.go#L54-L54
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: tools/mailer/smtp.go:54
// go: `func (m *SMTP) Send(message *mailer.Message) error` dials the configured
//     host, upgrades opportunistically via STARTTLS (implicit TLS when
//     `Settings.SMTP.TLS` is true), authenticates with the configured
//     `AuthMethod` (PLAIN or LOGIN), sends `EHLO <localName>` when a local name
//     is configured, and surfaces negative replies as errors. The AUTH guard is
//     Go's `net/smtp` one: credentials are refused on an unencrypted connection
//     unless the host is localhost.
//     Forward mapping: `SMTP.Send` -> `ferrobase_jobs::mailer::SmtpMailer`
//     (`Mailer::send`), `Settings.SMTP` -> `SmtpConfig`, `AuthMethod` ->
//     `SmtpAuthMethod`.
//
// Design intent: the transport is the one component an extension cannot fake.
// The scenario runs it against a loopback SMTP server that speaks the same
// dialogue a corporate relay does — greeting, EHLO, AUTH LOGIN, MAIL FROM,
// RCPT TO, DATA — and asserts what the server actually saw: the configured
// local name, the decoded credentials, the recipient the hook rewrote, and the
// MIME payload. It then pins the two failure contracts an operator hits:
// rejected credentials are a `535` error, and `tls = true` against a plaintext
// listener is a handshake error rather than a silent cleartext send.
//
// Boundary note: the opportunistic STARTTLS *upgrade* needs a TLS server
// certificate, which this package cannot mint without a new dependency. The
// fake server therefore omits the STARTTLS capability (the client then sends
// the same dialogue a local relay sees), and the TLS-branch contract asserted
// here is the implicit-TLS handshake failure; the upgrade path itself is
// covered by `ferrobase-jobs`'s own transport tests.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrobase_core::ChainEvent;
use ferrobase_jobs::mailer::{
    MailAddress, Mailer, Message, SmtpAuthMethod, SmtpConfig, SmtpMailer,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::OwnedReadHalf;
use tokio::net::{TcpListener, TcpStream};

use crate::boot_with;

/// SMTP username the fake relay accepts.
const SMTP_USERNAME: &str = "corpus-user";
/// SMTP password the fake relay accepts.
const SMTP_PASSWORD: &str = "corpus-secret";
/// `Settings.SMTP.LocalName` configured on the mailer.
const SMTP_LOCAL_NAME: &str = "corpus-relay.example";
/// Address the `OnMailerSend` hook rewrites the envelope to.
const REDIRECTED_RECIPIENT: &str = "redirected@example.com";

/// What the fake relay observed on one connection.
#[derive(Debug, Default)]
struct SmtpLog {
    greeting: String,
    username: String,
    password: String,
    recipients: Vec<String>,
    data: String,
}

/// Shared log of the last connection the fake relay served.
type Log = Arc<Mutex<SmtpLog>>;

#[tokio::test]
async fn spec_platform_mailer_001() {
    let (addr, log) = start_fake_smtp().await;

    let app = boot_with(|hooks| {
        hooks.on_mailer_send.bind(|event| {
            // A relay extension can reroute the envelope before delivery.
            event.message.to = vec![MailAddress::new(REDIRECTED_RECIPIENT)];
            Box::pin(async move { event.next().await })
        });
    })
    .await;

    let mut config = SmtpConfig::new("127.0.0.1", addr.port())
        .with_credentials(SMTP_USERNAME, SMTP_PASSWORD)
        .with_local_name(SMTP_LOCAL_NAME)
        .with_auth_method(SmtpAuthMethod::Login);
    config.enabled = true;

    // `app.NewMailClient()` in PocketBase: the production send path over the
    // real SMTP transport.
    let smtp: Arc<dyn Mailer> =
        Arc::new(SmtpMailer::new(config.clone()).with_timeout(Duration::from_secs(10)));
    app.app().set_mailer_override(smtp);

    let message = Message::new()
        .with_from(("Corpus Support", "support@corpus.local"))
        .with_to("original@example.com")
        .with_subject("SMTP transport")
        .with_html("<p>Hello through the real transport</p>");

    app.app()
        .send_mail(message.clone())
        .await
        .expect("the real SMTP transport delivers through the fake relay");

    {
        let log = log.lock().expect("smtp log");
        assert!(
            log.greeting.starts_with("EHLO corpus-relay.example"),
            "the configured LocalName is the EHLO domain, got {:?}",
            log.greeting
        );
        assert_eq!(log.username, SMTP_USERNAME, "AUTH LOGIN username");
        assert_eq!(log.password, SMTP_PASSWORD, "AUTH LOGIN password");
        assert_eq!(
            log.recipients,
            [REDIRECTED_RECIPIENT.to_owned()],
            "the hook's recipient rewrite reaches the SMTP envelope"
        );
        assert!(
            log.data.contains("Subject: SMTP transport"),
            "the DATA payload carries the MIME headers: {}",
            log.data
        );
        assert!(
            log.data.contains("Hello through the real transport"),
            "the DATA payload carries the MIME body"
        );
    }

    // Wrong credentials: the relay's 535 reply surfaces as an error.
    let mut bad_config = config.clone();
    bad_config.password = "wrong-secret".to_owned();
    let bad = SmtpMailer::new(bad_config).with_timeout(Duration::from_secs(10));
    let error = bad
        .send(&message)
        .await
        .expect_err("wrong credentials are rejected");
    assert!(
        error.to_string().contains("535"),
        "negative replies keep Go's `%03d %q` shape: {error}"
    );

    // `Settings.SMTP.TLS = true` is implicit TLS: a plaintext listener is a
    // handshake failure, never a cleartext delivery.
    let mut tls_config = config;
    tls_config.tls = true;
    let tls = SmtpMailer::new(tls_config).with_timeout(Duration::from_secs(5));
    let error = tls
        .send(&message)
        .await
        .expect_err("implicit TLS against a plaintext server fails");
    assert!(
        error.to_string().to_lowercase().contains("tls"),
        "the TLS mode reports a handshake error: {error}"
    );
}

/// Starts a loopback SMTP relay that speaks greeting/EHLO/AUTH LOGIN/DATA.
async fn start_fake_smtp() -> (std::net::SocketAddr, Log) {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind the fake SMTP relay");
    let addr = listener.local_addr().expect("fake SMTP relay address");
    let log: Log = Arc::default();
    let server_log = Arc::clone(&log);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let log = Arc::clone(&server_log);
            tokio::spawn(async move { serve_smtp(stream, log).await });
        }
    });
    (addr, log)
}

/// Serves one SMTP connection.
async fn serve_smtp(stream: TcpStream, log: Log) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    // The greeting is written first; an implicit-TLS client receives these
    // ASCII bytes in place of a ServerHello and fails its handshake, which is
    // Go's `tls: first record does not look like a TLS handshake` case.
    if write_half
        .write_all(b"220 fake-smtp ESMTP\r\n")
        .await
        .is_err()
    {
        return;
    }
    let Some(first) = read_command(&mut reader).await else {
        return;
    };
    let upper = first.to_ascii_uppercase();
    if !upper.starts_with("EHLO") && !upper.starts_with("HELO") {
        return;
    }
    if log.lock().expect("smtp log").greeting.is_empty() {
        log.lock().expect("smtp log").greeting = first;
    }
    // No STARTTLS capability: the client proceeds with the plaintext dialogue.
    if write_half
        .write_all(b"250-fake-smtp\r\n250-AUTH LOGIN PLAIN\r\n250 8BITMIME\r\n")
        .await
        .is_err()
    {
        return;
    }

    loop {
        let Some(command) = read_command(&mut reader).await else {
            return;
        };
        let upper = command.to_ascii_uppercase();
        let reply = if upper.starts_with("AUTH LOGIN") {
            if write_half.write_all(b"334 VXNlcm5hbWU6\r\n").await.is_err() {
                return;
            }
            let Some(user) = read_command(&mut reader).await else {
                return;
            };
            if write_half.write_all(b"334 UGFzc3dvcmQ6\r\n").await.is_err() {
                return;
            }
            let Some(pass) = read_command(&mut reader).await else {
                return;
            };
            let username = decode_base64(user.trim());
            let password = decode_base64(pass.trim());
            {
                let mut log = log.lock().expect("smtp log");
                log.username = username.clone();
                log.password = password.clone();
            }
            if username == SMTP_USERNAME && password == SMTP_PASSWORD {
                "235 2.7.0 Authentication successful\r\n".to_owned()
            } else {
                "535 5.7.8 Authentication credentials invalid\r\n".to_owned()
            }
        } else if upper.starts_with("AUTH PLAIN") {
            "235 2.7.0 Authentication successful\r\n".to_owned()
        } else if upper.starts_with("MAIL FROM") {
            "250 2.1.0 Sender accepted\r\n".to_owned()
        } else if upper.starts_with("RCPT TO") {
            let recipient = command
                .split(':')
                .nth(1)
                .map(str::trim)
                .map(|value| value.trim_start_matches('<').trim_end_matches('>'))
                .unwrap_or_default()
                .to_owned();
            log.lock().expect("smtp log").recipients.push(recipient);
            "250 2.1.5 Recipient accepted\r\n".to_owned()
        } else if upper == "DATA" {
            if write_half
                .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                .await
                .is_err()
            {
                return;
            }
            let mut payload = String::new();
            loop {
                let Some(line) = read_command(&mut reader).await else {
                    return;
                };
                if line == "." {
                    break;
                }
                payload.push_str(&line);
                payload.push('\n');
            }
            log.lock().expect("smtp log").data = payload;
            "250 2.0.0 Ok: queued\r\n".to_owned()
        } else if upper == "QUIT" {
            let _ = write_half.write_all(b"221 2.0.0 Bye\r\n").await;
            return;
        } else if upper == "RSET" || upper == "NOOP" {
            "250 2.0.0 Ok\r\n".to_owned()
        } else if upper == "*" {
            "501 5.5.4 Authentication aborted\r\n".to_owned()
        } else {
            // Repeated EHLO/HELO and anything unknown get a success so the
            // dialogue stays on the paths under test.
            "250 2.0.0 Ok\r\n".to_owned()
        };
        if write_half.write_all(reply.as_bytes()).await.is_err() {
            return;
        }
    }
}

/// Reads one CRLF-terminated command line, without the terminator.
async fn read_command(reader: &mut BufReader<OwnedReadHalf>) -> Option<String> {
    let mut bytes = Vec::new();
    match reader.read_until(b'\n', &mut bytes).await {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(
            String::from_utf8_lossy(&bytes)
                .trim_end_matches(['\r', '\n'])
                .to_owned(),
        ),
    }
}

/// Decodes standard base64 (the AUTH LOGIN challenge answers).
fn decode_base64(input: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut lookup = [None; 256];
    for (index, byte) in ALPHABET.iter().enumerate() {
        lookup[*byte as usize] = Some(index as u8);
    }
    let mut bits = 0u32;
    let mut bit_count = 0u32;
    let mut output = Vec::new();
    for byte in input.bytes() {
        if byte == b'=' {
            break;
        }
        let Some(value) = lookup[byte as usize] else {
            continue;
        };
        bits = (bits << 6) | u32::from(value);
        bit_count += 6;
        if bit_count >= 8 {
            bit_count -= 8;
            output.push((bits >> bit_count) as u8);
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}
