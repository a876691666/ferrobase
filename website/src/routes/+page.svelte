<script>
  import landing from '$lib/content/landing.html?raw';
  import { site } from '$lib/site.js';
</script>

<svelte:head>
  <title>Ferrobase - The iron box for your data</title>
  <meta
    name="description"
    content="Ferrobase is a PocketBase-compatible backend in a single Rust binary: SQLite, REST/SSE, auth, files and an admin dashboard."
  />
  <meta property="og:title" content="Ferrobase - The iron box for your data" />
  <meta
    property="og:description"
    content="A PocketBase-compatible backend in one Rust binary. {site.compat} compatible."
  />
</svelte:head>

{@html landing}
