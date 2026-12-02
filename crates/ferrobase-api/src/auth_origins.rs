//! `_authOrigins` tracking and the new-location login alert.
//!
//! Ports PocketBase's `apis/authAlert` (`apis/record_helpers.go`): every
//! successful password/OTP/OAuth2 login stores an origin fingerprint
//! (MD5 of `realIP + userAgent`) and emails an alert when the origin is new
//! (except for the very first login). Only the last [`MAX_AUTH_ORIGINS`] origins
//! are kept.

use ferrobase_core::App;
use ferrobase_schema::{Collection, quote_identifier};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, params_from_iter};
use serde_json::Map;

/// Go's `maxAuthOrigins` (`apis/record_helpers.go`).
const MAX_AUTH_ORIGINS: usize = 5;

/// Tracks the login origin and sends the new-location alert when needed.
///
/// Errors are non-fatal for the auth response: Go logs and continues when the
/// alert cannot be stored or mailed.
pub(crate) async fn track_auth_alert(
    app: &App,
    collection: &Collection,
    record_id: &str,
    ip: &str,
    user_agent: &str,
) -> Result<(), String> {
    let options = collection
        .options
        .as_auth()
        .map_err(|error| error.to_string())?;
    if !options.auth_alert.enabled {
        return Ok(());
    }
    let Some(origins_collection) = app.collection(ferrobase_auth::COLLECTION_NAME_AUTH_ORIGINS)
    else {
        return Ok(());
    };

    // Go truncates the user agent to 200 chars and appends "...".
    let user_agent = if user_agent.len() > 200 {
        let mut end = 200;
        while end > 0 && !user_agent.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &user_agent[..end])
    } else {
        user_agent.to_owned()
    };
    let fingerprint = md5_hex(format!("{ip}{user_agent}").as_bytes());

    let collection_id = collection.id.clone();
    let record_id_value = record_id.to_owned();
    let origins_collection_for_query = origins_collection.clone();
    let origins = app
        .db()
        .with_conn_retry(move |conn| {
            load_origins(
                conn,
                &origins_collection_for_query,
                &collection_id,
                &record_id_value,
            )
        })
        .await
        .map_err(|error| error.to_string())?;

    let is_first_login = origins.is_empty();
    let current = origins
        .iter()
        .find(|origin| origin.fingerprint == fingerprint)
        .cloned();

    let record = load_record(app, collection, record_id).await?;
    let email = record
        .as_ref()
        .and_then(|record| record.get("email"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();

    if current.is_none() && !is_first_login && !email.is_empty() {
        let info = format!(
            "{} - {} {}",
            crate::records::now_timestamp(),
            ip,
            user_agent
        );
        if let Some(record) = record.as_ref()
            && let Err(error) =
                crate::record_mails::send_record_auth_alert(app, collection, record, &info).await
        {
            tracing::warn!(%error, "failed to send auth alert email");
        }
    }

    // Keep only the most recent origins (Go deletes the oldest before saving
    // the new one).
    if current.is_none() && origins.len() >= MAX_AUTH_ORIGINS {
        for origin in origins.iter().skip(MAX_AUTH_ORIGINS - 1) {
            let id = origin.id.clone();
            if let Err(error) = delete_origin(app, &origins_collection, &id).await {
                tracing::warn!(%error, %id, "failed to delete old auth origin");
            }
        }
    }

    match current {
        Some(origin) => update_origin(app, &origins_collection, &origin.id).await,
        None => {
            insert_origin(
                app,
                &origins_collection,
                &collection.id,
                record_id,
                &fingerprint,
            )
            .await
        }
    }
}

#[derive(Debug, Clone)]
struct AuthOriginRow {
    id: String,
    fingerprint: String,
}

fn load_origins(
    conn: &Connection,
    origins_collection: &Collection,
    collection_id: &str,
    record_id: &str,
) -> rusqlite::Result<Vec<AuthOriginRow>> {
    let table = quote_identifier(&origins_collection.name);
    let sql = format!(
        "SELECT id, fingerprint FROM {table} \
         WHERE collectionRef = ?1 AND recordRef = ?2 ORDER BY created DESC"
    );
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map([collection_id, record_id], |row| {
        Ok(AuthOriginRow {
            id: row.get(0)?,
            fingerprint: row.get(1)?,
        })
    })?;
    rows.collect()
}

async fn load_record(
    app: &App,
    collection: &Collection,
    record_id: &str,
) -> Result<Option<Map<String, serde_json::Value>>, String> {
    let table = quote_identifier(&collection.name);
    let sql = format!("SELECT * FROM {table} WHERE id = ?1");
    let record_id = record_id.to_owned();
    let collection = collection.clone();
    app.db()
        .with_conn_retry(move |conn| {
            let mut statement = conn.prepare(&sql)?;
            let mut rows = statement.query([&record_id])?;
            rows.next()?
                .map(|row| {
                    crate::records::row_to_record(&collection, row)
                        .map(|record| record.to_api_map())
                })
                .transpose()
        })
        .await
        .map_err(|error| error.to_string())
}

async fn insert_origin(
    app: &App,
    origins_collection: &Collection,
    collection_id: &str,
    record_id: &str,
    fingerprint: &str,
) -> Result<(), String> {
    let id = crate::records::generate_id(origins_collection);
    let now = crate::records::now_timestamp();
    let table = quote_identifier(&origins_collection.name);
    let sql = format!(
        "INSERT INTO {table} (`id`, `collectionRef`, `recordRef`, `fingerprint`, `created`, `updated`) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)"
    );
    let values = [
        SqlValue::Text(id),
        SqlValue::Text(collection_id.to_owned()),
        SqlValue::Text(record_id.to_owned()),
        SqlValue::Text(fingerprint.to_owned()),
        SqlValue::Text(now),
    ];
    app.db()
        .with_write_retry(move |conn| conn.execute(&sql, params_from_iter(values.iter())))
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

async fn update_origin(
    app: &App,
    origins_collection: &Collection,
    origin_id: &str,
) -> Result<(), String> {
    let table = quote_identifier(&origins_collection.name);
    let sql = format!("UPDATE {table} SET `updated` = ?1 WHERE `id` = ?2");
    let values = [
        SqlValue::Text(crate::records::now_timestamp()),
        SqlValue::Text(origin_id.to_owned()),
    ];
    app.db()
        .with_write_retry(move |conn| conn.execute(&sql, params_from_iter(values.iter())))
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

async fn delete_origin(
    app: &App,
    origins_collection: &Collection,
    origin_id: &str,
) -> Result<(), String> {
    let table = quote_identifier(&origins_collection.name);
    let sql = format!("DELETE FROM {table} WHERE `id` = ?1");
    let origin_id = origin_id.to_owned();
    app.db()
        .with_write_retry(move |conn| conn.execute(&sql, [&origin_id]))
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Returns the lowercase MD5 hex digest of `input` (Go's `security.MD5`).
pub(crate) fn md5_hex(input: &[u8]) -> String {
    let digest = md5(input);
    let mut out = String::with_capacity(32);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// RFC 1321 MD5.
fn md5(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut message = input.to_vec();
    let bit_len = (message.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in message.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (index, word) in m.iter_mut().enumerate() {
            let start = index * 4;
            *word = u32::from_le_bytes([
                chunk[start],
                chunk[start + 1],
                chunk[start + 2],
                chunk[start + 3],
            ]);
        }

        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    digest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_matches_the_rfc_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"The quick brown fox jumps over the lazy dog"),
            "9e107d9d372bb6826bd81d3542a419d6"
        );
    }
}
