//! Periodic cleanup SQL shared by PocketBase's internal cron jobs.
//!
//! PocketBase derives the session lifetime from the *auth collection* that
//! issued it: `options.otp.duration` for `_otps` and `options.mfa.duration` for
//! `_mfas` (both in seconds). [`delete_expired_otps`] and
//! [`delete_expired_mfas`] reproduce `App.DeleteExpiredOTPs` /
//! `App.DeleteExpiredMFAs`: for every auth collection they delete the rows whose
//! `created` is strictly older than `now - duration`.
//!
//! ```no_run
//! use chrono::Utc;
//! use ferrobase_jobs::cleanup::{ExpiringCollection, delete_expired_otps};
//!
//! # fn example(conn: &rusqlite::Connection) -> ferrobase_jobs::Result<()> {
//! let collections = [ExpiringCollection::new("pbc_users", 180)];
//! let deleted = delete_expired_otps(conn, &collections, Utc::now())?;
//! # let _ = deleted;
//! # Ok(())
//! # }
//! ```
//!
//! The table names are compile-time constants, the collection ids and cutoffs
//! are always bound parameters.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, params};

use crate::datetime;
use crate::error::Result;

/// Table holding the expiring OTP sessions.
pub const OTPS_TABLE: &str = "_otps";

/// Table holding the expiring MFA sessions.
pub const MFAS_TABLE: &str = "_mfas";

/// The session lifetime of one auth collection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExpiringCollection {
    /// Collection id stored in `_otps.collectionRef` / `_mfas.collectionRef`.
    pub collection_ref: String,
    /// Lifetime in seconds (`options.otp.duration` / `options.mfa.duration`).
    pub duration_seconds: i64,
}

impl ExpiringCollection {
    /// Creates a cleanup target.
    pub fn new(collection_ref: impl Into<String>, duration_seconds: i64) -> Self {
        Self {
            collection_ref: collection_ref.into(),
            duration_seconds: duration_seconds.max(0),
        }
    }

    /// PocketBase's `minValidDate` (`now - duration`) in the database layout.
    fn cutoff(&self, now: DateTime<Utc>) -> String {
        let cutoff = now - chrono::Duration::seconds(self.duration_seconds);
        datetime::format_datetime(&cutoff)
    }
}

/// Deletes expired `_otps` rows and returns how many were removed.
///
/// Mirrors `App.DeleteExpiredOTPs`: one `DELETE` per auth collection because
/// each collection may configure a different OTP lifetime.
pub fn delete_expired_otps(
    connection: &Connection,
    collections: &[ExpiringCollection],
    now: DateTime<Utc>,
) -> Result<usize> {
    delete_expired(connection, OTPS_TABLE, collections, now)
}

/// Deletes expired `_mfas` rows and returns how many were removed.
///
/// Mirrors `App.DeleteExpiredMFAs`.
pub fn delete_expired_mfas(
    connection: &Connection,
    collections: &[ExpiringCollection],
    now: DateTime<Utc>,
) -> Result<usize> {
    delete_expired(connection, MFAS_TABLE, collections, now)
}

/// Deletes expired rows from `table` for every collection.
///
/// Duplicate `collection_ref` entries are collapsed so a malformed collection
/// cache can never delete the same rows twice (the second delete would just be
/// a no-op, but counting stays honest).
///
/// `table` is private to this module: every caller goes through one of the two
/// typed wrappers above, so no caller-controlled identifier reaches the SQL.
fn delete_expired(
    connection: &Connection,
    table: &str,
    collections: &[ExpiringCollection],
    now: DateTime<Utc>,
) -> Result<usize> {
    let sql = format!("DELETE FROM `{table}` WHERE `collectionRef` = ?1 AND `created` < ?2");

    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut deleted = 0;
    for collection in collections {
        // Deduplicate by reference; skip repeats after the first.
        if !seen.insert(collection.collection_ref.as_str()) {
            continue;
        }
        // Table names are compile-time constants from the typed wrappers; the
        // collection id and cutoff stay bound parameters.
        let removed = connection.execute(
            &sql,
            params![collection.collection_ref, collection.cutoff(now)],
        )?;
        deleted += removed;
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn connection() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE `_otps` (
                    `id` TEXT PRIMARY KEY,
                    `collectionRef` TEXT NOT NULL,
                    `recordRef` TEXT NOT NULL,
                    `created` TEXT NOT NULL
                 );
                 CREATE TABLE `_mfas` (
                    `id` TEXT PRIMARY KEY,
                    `collectionRef` TEXT NOT NULL,
                    `recordRef` TEXT NOT NULL,
                    `created` TEXT NOT NULL
                 );",
            )
            .unwrap();
        connection
    }

    fn at(day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, day, hour, minute, 0).unwrap()
    }

    fn seed(connection: &Connection, table: &str, id: &str, collection: &str, created: &str) {
        connection
            .execute(
                &format!(
                    "INSERT INTO `{table}` (`id`, `collectionRef`, `recordRef`, `created`) VALUES (?1, ?2, 'r1', ?3)"
                ),
                params![id, collection, created],
            )
            .unwrap();
    }

    #[test]
    fn deletes_only_rows_older_than_each_collection_duration() {
        let connection = connection();
        let now = at(10, 12, 0);

        // OTP collection: 180s lifetime -> cutoff 11:57.
        seed(
            &connection,
            OTPS_TABLE,
            "old",
            "otpcol",
            "2026-01-10 11:56:59.999Z",
        );
        seed(
            &connection,
            OTPS_TABLE,
            "fresh",
            "otpcol",
            "2026-01-10 11:57:00.000Z",
        );
        seed(
            &connection,
            OTPS_TABLE,
            "other",
            "othercol",
            "2026-01-01 00:00:00.000Z",
        );

        // MFA collection: 600s lifetime -> cutoff 11:50.
        seed(
            &connection,
            MFAS_TABLE,
            "mold",
            "mfacol",
            "2026-01-10 11:49:59.999Z",
        );
        seed(
            &connection,
            MFAS_TABLE,
            "mfresh",
            "mfacol",
            "2026-01-10 11:50:00.000Z",
        );

        let otp_targets = [ExpiringCollection::new("otpcol", 180)];
        let deleted = delete_expired_otps(&connection, &otp_targets, now).unwrap();
        assert_eq!(deleted, 1);
        let remaining: i64 = connection
            .query_row("SELECT COUNT(*) FROM `_otps`", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, 2, "fresh and foreign-collection rows stay");

        let mfa_targets = [ExpiringCollection::new("mfacol", 600)];
        let deleted = delete_expired_mfas(&connection, &mfa_targets, now).unwrap();
        assert_eq!(deleted, 1);
        let remaining: i64 = connection
            .query_row("SELECT COUNT(*) FROM `_mfas`", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, 1);
    }

    #[test]
    fn empty_targets_and_zero_deletes_are_noops() {
        let connection = connection();
        let now = at(10, 12, 0);
        seed(
            &connection,
            OTPS_TABLE,
            "old",
            "otpcol",
            "2026-01-01 00:00:00.000Z",
        );

        assert_eq!(delete_expired_otps(&connection, &[], now).unwrap(), 0);

        let deleted =
            delete_expired_otps(&connection, &[ExpiringCollection::new("otpcol", 180)], now)
                .unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(
            delete_expired_otps(&connection, &[ExpiringCollection::new("otpcol", 180)], now)
                .unwrap(),
            0
        );
    }

    #[test]
    fn duplicate_collection_targets_are_deduplicated() {
        let connection = connection();
        let now = at(10, 12, 0);
        seed(
            &connection,
            OTPS_TABLE,
            "old",
            "otpcol",
            "2026-01-01 00:00:00.000Z",
        );

        let deleted = delete_expired_otps(
            &connection,
            &[
                ExpiringCollection::new("otpcol", 180),
                ExpiringCollection::new("otpcol", 180),
            ],
            now,
        )
        .unwrap();
        assert_eq!(deleted, 1);
    }
}
