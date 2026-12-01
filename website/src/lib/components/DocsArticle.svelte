<script>
  import { base } from '$app/paths';
  import { icons } from '$lib/icons.js';

  export let pageData;
  export let next = null;
</script>

<svelte:head>
  <title>{pageData.title} - Docs - Ferrobase</title>
  <meta name="description" content={pageData.description} />
</svelte:head>

<nav class="breadcrumbs" aria-label="Breadcrumb"><span class="breadcrumb-item">{pageData.breadcrumb}</span></nav>
<article class="content">{@html pageData.body}</article>
{#if next}
  <div class="docs-footer">
    <a class="btn btn-outline btn-next" href="{base}/docs/{next.slug}/">
      <span class="txt">Next: {next.title}</span>{@html icons.arrow}
    </a>
  </div>
{/if}
