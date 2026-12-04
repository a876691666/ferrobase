// id: life-009
// source: pockethost/pockethost https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/edge/platform.go#L28-L50 (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go:
//   app.OnServe().BindFunc(func(e *core.ServeEvent) error {
//       e.Router.GET("/api/ph/backup", func(re *core.RequestEvent) error {
//           got := re.Request.Header.Get("x-ph-backup-token")
//           if token == "" || subtle.ConstantTimeCompare([]byte(got), []byte(token)) != 1 {
//               return re.JSON(http.StatusUnauthorized, map[string]string{"error": "Unauthorized"})
//           }
//           const prefix = "@auto_pb_backup_"
//           name := prefix + "ph_" + time.Now().UTC().Format("20060102150405") + ".zip"
//           if err := re.App.CreateBackup(re.Request.Context(), name); err != nil {
//               return re.JSON(http.StatusConflict, map[string]string{"error": "Backup failed"})
//           }
//           removed := 0
//           if keep := re.App.Settings().Backups.CronMaxKeep; keep > 0 {
//               fsys, err := re.App.NewBackupsFilesystem()
//               if err == nil {
//                   defer fsys.Close()
//                   files, _ := fsys.List(prefix)
//                   sort.Slice(files, func(i, j int) bool { return files[i].ModTime.After(files[j].ModTime) })
//                   for _, f := range files[min(keep, len(files)):] {
//                       if fsys.Delete(f.Key) == nil {
//                           removed++
//                       }
//                   }
//               }
//           }
//           return re.JSON(http.StatusOK, map[string]int{"removed": removed})
//       })
//       return e.Next()
//   })
//
// Mapping: `OnServe` → `ServerBuilder::on_serve` (the route is registered after
// bind, before freeze); `App.CreateBackup` → `BackupManager::create`;
// `NewBackupsFilesystem().List/Delete` → `BackupManager::list_with_prefix` /
// `prune_backups`; `Settings().Backups.CronMaxKeep` → `Settings::backups.cron_max_keep`.
// Deviation: the token comparison is a plain equality (the test is about route
// mounting and retention, not timing attacks), and the archive name carries an
// extra sequence suffix so two backups in the same second stay distinct.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ferrobase_api::server::RouteContext;
use ferrobase_core::Settings;
use http::StatusCode;
use serde_json::json;

use super::{header, start_server};
use crate::boot;

const TOKEN: &str = "ph-backup-token";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn life_009() {
    let app = boot().await;
    let settings = Settings {
        backups: ferrobase_core::BackupsConfig {
            cron_max_keep: 1,
            ..ferrobase_core::BackupsConfig::default()
        },
        ..Settings::default()
    };
    app.app()
        .save_settings(settings)
        .await
        .expect("keep one backup");

    let sequence = Arc::new(AtomicU64::new(0));
    let server = start_server(app.app_arc(), move |builder| {
        builder.on_serve(move |event| {
            event
                .routes
                .get("/api/ph/backup", move |context: RouteContext| {
                    let sequence = Arc::clone(&sequence);
                    async move {
                        let supplied = context
                            .request()
                            .headers()
                            .get("x-ph-backup-token")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default();
                        if supplied != TOKEN {
                            return (StatusCode::UNAUTHORIZED, String::from("Unauthorized"));
                        }
                        let app = context.app();
                        let millis = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|duration| duration.as_millis())
                            .unwrap_or(0);
                        let suffix = sequence.fetch_add(1, Ordering::SeqCst);
                        let name = format!("@auto_pb_backup_ph_{millis}_{suffix}.zip");
                        if app.backups().create(Some(&name)).is_err() {
                            return (StatusCode::CONFLICT, String::from("Backup failed"));
                        }
                        let keep = app.settings().backups.cron_max_keep;
                        let removed = if keep > 0 {
                            app.backups()
                                .prune_backups(
                                    "@auto_pb_backup_",
                                    usize::try_from(keep).unwrap_or(0),
                                )
                                .map(|keys| keys.len())
                                .unwrap_or(0)
                        } else {
                            0
                        };
                        (StatusCode::OK, json!({ "removed": removed }).to_string())
                    }
                });
            Ok(())
        });
    })
    .await;

    let unauthorized = server
        .get_with_headers("/api/ph/backup", header("x-ph-backup-token", "wrong"))
        .await;
    assert_eq!(
        unauthorized.status,
        StatusCode::UNAUTHORIZED,
        "a wrong token must be rejected"
    );

    let first = server
        .get_with_headers("/api/ph/backup", header("x-ph-backup-token", TOKEN))
        .await;
    assert_eq!(
        first.status,
        StatusCode::OK,
        "first backup: {}",
        first.text()
    );
    assert_eq!(first.json()["removed"], 0, "nothing to prune yet");

    let second = server
        .get_with_headers("/api/ph/backup", header("x-ph-backup-token", TOKEN))
        .await;
    assert_eq!(
        second.status,
        StatusCode::OK,
        "second backup: {}",
        second.text()
    );
    assert_eq!(
        second.json()["removed"],
        1,
        "CronMaxKeep=1 must delete the older backup"
    );
    assert_eq!(
        app.app()
            .backups()
            .list_with_prefix("@auto_pb_backup_")
            .expect("list backups")
            .len(),
        1,
        "only one automatic backup may remain"
    );

    server.shutdown().await;
}
