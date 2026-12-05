<script>
  import { base } from '$app/paths';
  import { icons } from '$lib/icons.js';
  import { splitArticle, tableOfContents } from '$lib/toc.js';

  export let pageData;
  export let next = null;

  // "On this page" — every mature docs site we measured (PocketBase, Supabase,
  // Hasura) gives the reader the shape of a long page before scrolling it. Some
  // pages here are a thousand lines, so the headings are the only map.
  //
  // The list belongs *below* the page title: an "On this page" box printed above
  // the h1 reads as the page's heading, and it pushed the real title down for no
  // reason. The body is therefore split at the first </h1> — head (the title)
  // renders first, then the TOC, then the rest. A body without an h1 still
  // renders: head is empty and the TOC stays where it always was.
  //
  // Both helpers live in $lib/toc.js so tools/site/test-toc.mjs can prove this
  // without a build.
  $: parts = splitArticle(pageData.body);
  $: toc = tableOfContents(pageData.body);
</script>

<svelte:head>
  <title>{pageData.title} - Docs - Ferrobase</title>
  <meta name="description" content={pageData.description} />
</svelte:head>

<nav class="breadcrumbs" aria-label="Breadcrumb"><span class="breadcrumb-item">{pageData.breadcrumb}</span></nav>
<article class="content">
  {@html parts.head}
  {#if toc.length > 0}
    <nav class="page-toc" aria-label="On this page">
      <p class="page-toc-title">On this page</p>
      <ul>
        {#each toc as item (item.id)}
          <li class="page-toc-h{item.level}"><a href="#{item.id}">{item.label}</a></li>
        {/each}
      </ul>
    </nav>
  {/if}
  {@html parts.rest}
</article>
{#if next}
  <div class="docs-footer">
    <a class="btn btn-outline btn-next" href="{base}/docs/{next.slug}/">
      <span class="txt">Next: {next.title}</span>{@html icons.arrow}
    </a>
  </div>
{/if}