<script>
  import { base } from '$app/paths';
  import { icons } from '$lib/icons.js';
  import { site } from '$lib/site.js';

  export let onDocs = false;
</script>

<header class="page-header">
  <div class="wrapper">
    <div class="header-section left">
      <a href="{base}/" class="logo">
        <img src="{base}/assets/logo.svg" alt="Ferrobase logo" width="36" height="36" />
        <span class="txt">Ferro<strong>base</strong></span>
        <span class="version">v{site.version}</span>
      </a>
    </div>
    <div class="header-section center">
      <form class="searchbar" role="search" data-search>
        <span class="search-icon">{@html icons.search}</span>
        <input
          type="search"
          placeholder="Search documentation..."
          aria-label="Search documentation"
          autocomplete="off"
          spellcheck="false"
        />
        <div class="search-results" aria-label="Search results" hidden></div>
      </form>
    </div>
    <div class="header-section right">
      <nav class="main-menu" aria-label="Main">
        {#if onDocs}
          <a class="menu-link" href="{base}/docs/faq/">FAQ</a>
          <a class="menu-link" href="{base}/#compatibility">Compatibility</a>
          <a
            class="btn btn-circle btn-secondary"
            href={site.repo}
            title="GitHub repository"
            aria-label="GitHub repository">{@html icons.github}</a
          >
          <a class="btn btn-outline" href="{base}/#start"><span class="txt">Get started</span></a>
        {:else}
          <a class="menu-link" href="{base}/docs/">Docs</a>
          <a class="menu-link" href="{base}/docs/faq/">FAQ</a>
          <a
            class="btn btn-circle btn-secondary"
            href={site.repo}
            title="GitHub repository"
            aria-label="GitHub repository">{@html icons.github}</a
          >
          <a class="btn btn-outline" href="{site.repo}/releases"><span class="txt">Download</span></a>
        {/if}
      </nav>
    </div>
  </div>
</header>
