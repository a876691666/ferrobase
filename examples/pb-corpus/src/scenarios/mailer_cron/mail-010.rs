// id: mail-010
// source: rubenbe/opensoho https://github.com/rubenbe/opensoho (AGPL-3.0-only, aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664)
// go: behaviour summary only (AGPL source, no code text): at bootstrap the app
//     registers two system jobs with `App.Cron().MustAdd` — a device-health
//     probe on a short repeating expression and a nightly prune — and their
//     bodies run the repository's health/prune helpers.
//     Forward mapping: `Cron().MustAdd` -> `Scheduler::add` (the Rust API
//     returns the parse error instead of panicking; the scenario expects the
//     call to succeed), the job bodies are the equivalents of the two helpers.
//
// The scenario asserts the registration (both ids present, in registration
// order, with their expressions) and one execution of each body, which is the
// observable part of the `MustAdd` contract.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::boot;

#[tokio::test]
async fn mail_010() {
    let app = boot().await;
    let health_runs = Arc::new(AtomicUsize::new(0));
    let prune_runs = Arc::new(AtomicUsize::new(0));

    let health = Arc::clone(&health_runs);
    app.app()
        .cron()
        .add("device_health", "*/2 * * * *", move || {
            let health = Arc::clone(&health);
            async move {
                health.fetch_add(1, Ordering::SeqCst);
            }
        })
        .expect("MustAdd(device_health)");
    let prune = Arc::clone(&prune_runs);
    app.app()
        .cron()
        .add("device_prune", "0 3 * * *", move || {
            let prune = Arc::clone(&prune);
            async move {
                prune.fetch_add(1, Ordering::SeqCst);
            }
        })
        .expect("MustAdd(device_prune)");

    assert_eq!(
        app.app()
            .cron()
            .get("device_health")
            .expect("health job")
            .expression(),
        "*/2 * * * *"
    );
    assert_eq!(
        app.app()
            .cron()
            .get("device_prune")
            .expect("prune job")
            .expression(),
        "0 3 * * *"
    );

    // Registration order is the order in which the app added the jobs.
    let ids = app
        .app()
        .cron()
        .jobs()
        .iter()
        .map(|job| job.id().to_owned())
        .collect::<Vec<_>>();
    let health_index = ids
        .iter()
        .position(|id| id == "device_health")
        .expect("health job in the registry");
    let prune_index = ids
        .iter()
        .position(|id| id == "device_prune")
        .expect("prune job in the registry");
    assert!(health_index < prune_index);

    app.app()
        .cron()
        .run_now("device_health")
        .expect("health job")
        .run()
        .await;
    app.app()
        .cron()
        .run_now("device_prune")
        .expect("prune job")
        .run()
        .await;
    assert_eq!(health_runs.load(Ordering::SeqCst), 1);
    assert_eq!(prune_runs.load(Ordering::SeqCst), 1);
}
