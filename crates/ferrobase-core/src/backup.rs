//! App-level backup filesystem selection.
//!
//! Ports PocketBase's `BaseApp.NewBackupsFilesystem` (`core/base.go`): backups
//! go to the configured S3 bucket when `settings.backups.s3.enabled` is set and
//! to `pb_data/backups` otherwise.

use std::path::Path;

use ferrobase_jobs::JobsError;
use ferrobase_jobs::backup::BackupManager;

use crate::settings::Settings;

/// Builds a [`BackupManager`] for the current settings snapshot.
///
/// The app name (`settings.meta.appName`) is used by generated backup names and
/// the S3 destination comes from `settings.backups.s3`, so a settings save
/// applies to the next request/job without rebuilding anything else.
///
/// Returns [`JobsError::BackupStorage`] when S3 is enabled with an invalid
/// configuration (missing bucket/credentials/invalid endpoint), mirroring
/// `filesystem.NewS3`'s error.
pub fn backups_manager(data_dir: &Path, settings: &Settings) -> Result<BackupManager, JobsError> {
    let manager = BackupManager::new(data_dir).with_app_name(&settings.meta.app_name);

    if settings.backups.s3.enabled {
        manager.with_s3(settings.backups.s3.to_backup_s3_config())
    } else {
        Ok(manager)
    }
}
