# SMTP / mail delivery

Ferrobase's mailer is a wire-compatible port of PocketBase's
`tools/mailer.SMTPClient` (Go `net/smtp` + `mailyak`). It lives in
`ferrobase-jobs::mailer` and is selected by `App::mailer()` when
`settings.smtp.enabled` is true; otherwise the local `sendmail` fallback is
used, exactly like PocketBase.

## Connection and TLS

| `settings.smtp` | Behaviour |
|---|---|
| `tls: true` | Implicit TLS (SMTPS, usually port 465), certificate verified against the configured `host`. |
| `tls: false` | Plaintext connect; if the server advertises `STARTTLS`, upgrade before `AUTH`. A failing `STARTTLS` aborts the send — there is no cleartext fallback. |

With `tls: false`, a server that does **not** offer `STARTTLS` is still allowed
for `localhost`/`127.0.0.1`/`::1` relays. For every other host the credentials
are refused with Go's error text:

```
Failed to send the test email. Raw error:
unencrypted connection.
```

No `AUTH` or envelope bytes are sent in that case (`EHLO` followed by `QUIT`,
like Go). The check is the same one Go's `smtp.PlainAuth`/`smtpLoginAuth`
perform: it uses the *actual* connection state, so a remote relay that upgrades
through `STARTTLS` can still authenticate.

## Authentication

The configured `authMethod` (`PLAIN`, or `LOGIN`) is attempted even when the
server does not advertise it, matching Go's `net/smtp.Client.Auth` (which never
consults the advertised `AUTH` list). `LOGIN` follows the challenge dialogue;
other/legacy values such as `cram-md5` are normalized to `PLAIN` by the settings
layer, like PocketBase. Negative replies are reported with Go's
`net/textproto` format, e.g. `535 "5.7.8 Authentication credentials invalid"`.

`EHLO` uses `settings.smtp.localName` when configured and `localhost`
otherwise — Go's `net/smtp` default, not the OS hostname.

## Message format

Messages are serialized byte-for-byte like PocketBase/mailyak:

- `multipart/mixed; boundary=…; charset=UTF-8` wrapping a
  `multipart/alternative` with `text/plain` and `text/html` parts;
- quoted-printable bodies with Go's 76-column soft wrapping (including the
  trailing space html2text leaves before block line breaks);
- header order `From`, `MIME-Version`, `Date` (local `RFC1123Z`), `Subject`,
  `To`, `CC`, custom headers (including a generated 15-character
  mixed-case `Message-ID`), then `Content-Type`;
- `MAIL FROM:<…> BODY=8BITMIME` when the server advertises `8BITMIME`.

The plain-text part is produced by a port of PocketBase's `html2Text`
(`tools/mailer/html2text.go`), including its `[label](href)` links, `- ` list
prefixes and whitespace quirks.

## Certificate trust

Unlike the previous `webpki-roots`-only build, TLS verification uses the
**platform certificate store** (`rustls-native-certs`): the macOS keychain,
the Windows store, and `/etc/ssl/certs` on Linux. This matches PocketBase on
Linux, where a company-internal CA installed in the system store is honored.

If the platform store cannot be read, Ferrobase falls back to the Mozilla roots
bundled with `webpki-roots`. An extra PEM bundle can be trusted with:

```bash
FERROBASE_SMTP_CA_FILE=/etc/ssl/certs/internal-ca.pem ferrobase serve
```

The variable is read on every send and is a Ferrobase extension; PocketBase
only knows the platform store (plus `SSL_CERT_FILE` on Linux). Use it for
private/self-signed relays without installing the CA system-wide.