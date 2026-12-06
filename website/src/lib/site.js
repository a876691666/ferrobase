export const site = {
  name: 'Ferrobase',
  version: '0.1.0',
  compat: '0.42.3',
  repo: 'https://github.com/a876691666/ferrobase',
  siteUrl: 'https://a876691666.github.io/ferrobase'
};

export const guideItems = [
  ['how-to-use', 'How to use Ferrobase'],
  ['collections', 'Collections'],
  ['api-rules-and-filters', 'API rules and filters'],
  ['authentication', 'Authentication'],
  ['files-handling', 'Files upload and handling'],
  ['working-with-relations', 'Working with relations'],
  ['use-as-framework', 'Extending Ferrobase']
];

export const productionItem = ['going-to-production', 'Going to production'];
export const faqItem = ['faq', 'FAQ'];

export const apiItems = [
  ['api-records', 'API Records'],
  ['api-records-auth', 'API Records auth'],
  ['api-records-batch', 'API Records batch'],
  ['api-realtime', 'API Realtime'],
  ['api-files', 'API Files'],
  ['api-collections', 'API Collections'],
  ['api-collections-config', 'API Collections config'],
  ['api-settings', 'API Settings'],
  ['api-logs', 'API Logs'],
  ['api-backups', 'API Backups'],
  ['api-crons', 'API Crons'],
  ['api-sql', 'API SQL'],
  ['api-health', 'API Health']
];

export const rustItems = [
  ['rust-overview', 'Overview'],
  ['rust-event-hooks', 'Event hooks'],
  ['rust-event-hooks-reference', 'Event hooks ref'],
  ['rust-database', 'Database'],
  ['rust-record-operations', 'Record operations'],
  ['rust-record-proxy', 'Record proxy'],
  ['rust-routing', 'Routing'],
  ['rust-templates', 'Templates'],
  ['rust-console', 'Console commands'],
  ['rust-collections', 'Collections'],
  ['rust-migrations', 'Migrations'],
  ['rust-jobs-scheduling', 'Jobs scheduling'],
  ['rust-sending-emails', 'Sending emails'],
  ['rust-realtime', 'Realtime messaging'],
  ['rust-filesystem', 'Filesystem'],
  ['rust-logging', 'Logging'],
  ['rust-testing', 'Testing'],
  ['rust-miscellaneous', 'Miscellaneous']
];

// Sections rendered as drawers (collapsed until opened), by page slug.
//
// Curation, not detection: a section belongs here when its content is a set of
// self-contained items — an endpoint, a method cluster, a hook family. Coherent
// explanations and reference tables stay open even when the page is long; see
// docs/adr/0010-docs-outline-and-drawers.md. `npm run site:test` fails when an
// anchor below stops existing, so a renamed heading cannot silently un-fold.
//
// An anchor may be an `h2` or an `h3` (api-records folds `#update`/`#delete`
// out of `#crud` so one drawer is one endpoint). A parent and its child must
// not both be listed.
export const drawerSections = {
  // `authentication` stays open on purpose: its h3s are facets of one
  // explanation (header, rule semantics, request context), not items a reader
  // picks between — the exact case ADR 0010 D3 calls out as wrong to fold.
  'api-records': ['list', 'view', 'create', 'update', 'delete', 'files'],
  'api-collections': [
    'list',
    'view',
    'create',
    'update',
    'delete',
    'truncate',
    'collection-types',
    'field-types'
  ],
  'api-collections-config': ['import', 'meta', 'auth-options'],
  'api-settings': ['keys'],
  'api-records-auth': [
    'auth-with-password',
    'auth-refresh',
    'auth-methods',
    'auth-verification',
    'auth-password-reset',
    'auth-email-change',
    'auth-otp',
    'auth-oauth2',
    'auth-impersonate',
    'auth-sdk'
  ],
  authentication: ['oauth2', 'email-flows', 'tokens'],
  'files-handling': ['field-options', 'protected', 'thumbnails'],
  'rust-event-hooks': [
    'declaring',
    'construction',
    'with-instance',
    'assembly',
    'selector',
    'install-ctx',
    'install-report',
    'ctx',
    'multi-slot',
    'low-level'
  ],
  'rust-testing': ['hooks'],
  'rust-routing': ['declarative-routes', 'assembly']
};
