import body0 from './intro.html?raw';
import body1 from './how-to-use.html?raw';
import body2 from './collections.html?raw';
import body3 from './api-rules-and-filters.html?raw';
import body4 from './authentication.html?raw';
import body5 from './files-handling.html?raw';
import body6 from './working-with-relations.html?raw';
import body7 from './use-as-framework.html?raw';
import body8 from './going-to-production.html?raw';
import body9 from './faq.html?raw';
import body10 from './api-records.html?raw';
import body11 from './api-realtime.html?raw';
import body12 from './api-files.html?raw';
import body13 from './api-collections.html?raw';
import body14 from './api-settings.html?raw';
import body15 from './api-logs.html?raw';
import body16 from './api-backups.html?raw';
import body17 from './api-crons.html?raw';
import body18 from './api-sql.html?raw';
import body19 from './api-health.html?raw';
import body20 from './rust-overview.html?raw';
import body21 from './rust-event-hooks.html?raw';
import body22 from './rust-database.html?raw';
import body23 from './rust-collections.html?raw';
import body24 from './rust-migrations.html?raw';
import body25 from './rust-jobs-scheduling.html?raw';
import body26 from './rust-sending-emails.html?raw';
import body27 from './rust-realtime.html?raw';
import body28 from './rust-filesystem.html?raw';
import body29 from './rust-logging.html?raw';
import body30 from './rust-testing.html?raw';
import body31 from './rust-miscellaneous.html?raw';
import body32 from './rust-record-operations.html?raw';
import body33 from './rust-record-proxy.html?raw';
import body34 from './rust-routing.html?raw';
import body35 from './rust-templates.html?raw';
import body36 from './rust-console.html?raw';

export const pages = [
  { slug: "", title: "Introduction", description: "Ferrobase documentation: a PocketBase-compatible backend in Rust. Install, start the server, and read the compatibility summary.", breadcrumb: "Introduction", body: body0 },
  { slug: "how-to-use", title: "How to use Ferrobase", description: "Start Ferrobase, create the first superuser, open the dashboard, create a collection and connect an official PocketBase SDK.", breadcrumb: "How to use Ferrobase", body: body1 },
  { slug: "collections", title: "Collections", description: "Collection types, the 14 field types, schema synchronization, rules and the collections API in Ferrobase.", breadcrumb: "Collections", body: body2 },
  { slug: "api-rules-and-filters", title: "API rules and filters", description: "PocketBase filter expressions, API rule semantics and query parameters in Ferrobase.", breadcrumb: "API rules and filters", body: body3 },
  { slug: "authentication", title: "Authentication", description: "Password, OTP, MFA and OAuth2 authentication for auth collections and superusers in Ferrobase.", breadcrumb: "Authentication", body: body4 },
  { slug: "files-handling", title: "Files upload and handling", description: "Upload files with records, store them locally or in S3, serve thumbnails and protect downloads with file tokens.", breadcrumb: "Files upload and handling", body: body5 },
  { slug: "working-with-relations", title: "Working with relations", description: "Relation fields, expand, relation filters, cascade delete and back relations in Ferrobase.", breadcrumb: "Working with relations", body: body6 },
  { slug: "use-as-framework", title: "Extending Ferrobase", description: "Ferrobase replaces the JavaScript hook runtime with compile-time Rust plugins: the Plugin trait, typed hooks and the App API.", breadcrumb: "Extending Ferrobase", body: body7 },
  { slug: "going-to-production", title: "Going to production", description: "TLS, reverse proxies, systemd, Docker, data persistence, SMTP, S3 and operations for a Ferrobase deployment.", breadcrumb: "Going to production", body: body8 },
  { slug: "faq", title: "FAQ", description: "Ferrobase FAQ: PocketBase compatibility, SDKs, data directory, JavaScript hooks, production, scaling, auth, files and backups.", breadcrumb: "FAQ", body: body9 },
  { slug: "api-records", title: "API Records", description: "Record CRUD, pagination, filters, expand, batch, multipart uploads and auth-record endpoints in Ferrobase.", breadcrumb: "Web APIs reference - API Records", body: body10 },
  { slug: "api-realtime", title: "API Realtime", description: "SSE realtime endpoint, PB_CONNECT handshake, subscriptions and topics in Ferrobase.", breadcrumb: "Web APIs reference - API Realtime", body: body11 },
  { slug: "api-files", title: "API Files", description: "File token and file download endpoints, thumbnails and protected files in Ferrobase.", breadcrumb: "Web APIs reference - API Files", body: body12 },
  { slug: "api-collections", title: "API Collections", description: "Collection schema CRUD, field types, rules, auth options, view queries, import and meta endpoints.", breadcrumb: "Web APIs reference - API Collections", body: body13 },
  { slug: "api-settings", title: "API Settings", description: "Read and patch application settings, test mail/S3, and generate the Apple client secret in Ferrobase.", breadcrumb: "Web APIs reference - API Settings", body: body14 },
  { slug: "api-logs", title: "API Logs", description: "Request log list, filters, stats, levels, retention and truncation in Ferrobase.", breadcrumb: "Web APIs reference - API Logs", body: body15 },
  { slug: "api-backups", title: "API Backups", description: "Create, download, restore and manage backups, including S3 storage and archive format.", breadcrumb: "Web APIs reference - API Backups", body: body16 },
  { slug: "api-crons", title: "API Crons", description: "List and run scheduled cron jobs, including the built-in backup, logs and rate-limit jobs.", breadcrumb: "Web APIs reference - API Crons", body: body17 },
  { slug: "api-sql", title: "API SQL", description: "Execute SQL as a superuser, with read/write transactions, limits and error envelopes.", breadcrumb: "Web APIs reference - API SQL", body: body18 },
  { slug: "api-health", title: "API Health", description: "Health check, CORS and security headers in Ferrobase.", breadcrumb: "Web APIs reference - API Health", body: body19 },
  { slug: "rust-overview", title: "Rust Overview", description: "Compile-time Rust plugins, the Plugin trait, the hook ABI and the App surface in Ferrobase.", breadcrumb: "Extend with Rust - Overview", body: body20 },
  { slug: "rust-event-hooks", title: "Rust Event hooks", description: "Typed hooks, priorities, tags and error propagation in Ferrobase.", breadcrumb: "Extend with Rust - Event hooks", body: body21 },
  { slug: "rust-database", title: "Rust Database", description: "Read pool, serialized writer and transactions through app.db() in Ferrobase.", breadcrumb: "Extend with Rust - Database", body: body22 },
  { slug: "rust-collections", title: "Rust Collections", description: "Read collections and the schema cache, and persist collection changes in Ferrobase.", breadcrumb: "Extend with Rust - Collections", body: body23 },
  { slug: "rust-migrations", title: "Rust Migrations", description: "Compiled Rust schema migrations, the _migrations history and the migrate CLI in Ferrobase.", breadcrumb: "Extend with Rust - Migrations", body: body24 },
  { slug: "rust-jobs-scheduling", title: "Rust Jobs scheduling", description: "The cron scheduler and custom job registration through app.cron() in Ferrobase.", breadcrumb: "Extend with Rust - Jobs scheduling", body: body25 },
  { slug: "rust-sending-emails", title: "Rust Sending emails", description: "The Mailer trait, SMTP transport and override hook in Ferrobase.", breadcrumb: "Extend with Rust - Sending emails", body: body26 },
  { slug: "rust-realtime", title: "Rust Realtime messaging", description: "The realtime broker: clients, subscriptions and broadcast delivery in Ferrobase.", breadcrumb: "Extend with Rust - Realtime messaging", body: body27 },
  { slug: "rust-filesystem", title: "Rust Filesystem", description: "Storage, Upload, SaveOptions, thumbnails and streaming reads in Ferrobase.", breadcrumb: "Extend with Rust - Filesystem", body: body28 },
  { slug: "rust-logging", title: "Rust Logging", description: "tracing, request logs and the logs database in Ferrobase.", breadcrumb: "Extend with Rust - Logging", body: body29 },
  { slug: "rust-testing", title: "Rust Testing", description: "Unit, integration and differential tests for Ferrobase plugins.", breadcrumb: "Extend with Rust - Testing", body: body30 },
  { slug: "rust-miscellaneous", title: "Rust Miscellaneous", description: "Settings, expiring store, backups, restart handler and version constants in Ferrobase.", breadcrumb: "Extend with Rust - Miscellaneous", body: body31 },
  { slug: "rust-record-operations", title: "Rust Record operations", description: "Record model, app.Save, FindRecordById and the validation/hook pipeline: current Rust support and alternatives.", breadcrumb: "Extend with Rust - Record operations", body: body32 },
  { slug: "rust-record-proxy", title: "Rust Record proxy", description: "PocketBase RecordProxy semantics, typed field access and expand helpers in Rust.", breadcrumb: "Extend with Rust - Record proxy", body: body33 },
  { slug: "rust-routing", title: "Rust Routing", description: "Ferrobase's ServerBuilder host lifecycle (OnServe), RouteTable/RouteContext/Response APIs and the remaining plugin RouteSpec work.", breadcrumb: "Extend with Rust - Routing", body: body34 },
  { slug: "rust-templates", title: "Rust Templates", description: "Ferrobase's Rust text/template subset, the byte-identical mail-layout integration and rendering limits.", breadcrumb: "Extend with Rust - Templates", body: body35 },
  { slug: "rust-console", title: "Rust Console commands", description: "Custom CLI commands in PocketBase versus the fixed Ferrobase command set and maintenance alternatives.", breadcrumb: "Extend with Rust - Console commands", body: body36 }
];

export const bySlug = Object.fromEntries(pages.map((p) => [p.slug, p]));
