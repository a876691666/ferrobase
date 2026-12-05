<script>
  import { base } from '$app/paths';
  import { icons } from '$lib/icons.js';
  import { drawerBlocks, outlineFor, splitArticle } from '$lib/toc.js';
  import { drawerSections } from '$lib/site.js';
  import OutlineRail from '$lib/components/OutlineRail.svelte';

  export let pageData;
  export let next = null;

  // Foldable sections are an explicit per-page whitelist (`drawerSections` in
  // site.js): the renderer wraps only those anchors, so `content/*.html` is
  // never edited. `drawerBlocks()` keeps the original heading element as the
  // summary, which is why the id — and every link into the section — survives
  // folding. Everything not on the whitelist is emitted as untouched HTML.
  //
  // The same whitelist feeds `outlineFor()`, so the right-hand rail lists a
  // folded section as one entry and never links into a closed drawer. Both
  // helpers live in $lib/toc.js so tools/site/test-toc.mjs can prove the shape
  // without a build.
  $: parts = splitArticle(pageData.body);
  $: sections = drawerSections[pageData.slug] ?? [];
  $: blocks = drawerBlocks(parts.rest, sections);
  $: outline = outlineFor(pageData.body, sections);
</script>

<svelte:head>
  <title>{pageData.title} - Docs - Ferrobase</title>
  <meta name="description" content={pageData.description} />
</svelte:head>

<nav class="breadcrumbs" aria-label="Breadcrumb"><span class="breadcrumb-item">{pageData.breadcrumb}</span></nav>
<div class="docs-grid" class:has-rail={outline.length > 0}>
  <div class="docs-main">
    <article class="content">
      {@html parts.head}
      {#each blocks as block}
        {#if block.kind === 'drawer'}
          <details class="drawer" data-anchor={block.id}>
            <summary class="drawer-summary">
              {@html block.headingHtml}
              {#each block.methods as method}
                <span class="drawer-method">{method}</span>
              {/each}
            </summary>
            <div class="drawer-body">{@html block.bodyHtml}</div>
          </details>
        {:else}
          {@html block.html}
        {/if}
      {/each}
    </article>
    {#if next}
      <div class="docs-footer">
        <a class="btn btn-outline btn-next" href="{base}/docs/{next.slug}/">
          <span class="txt">Next: {next.title}</span>{@html icons.arrow}
        </a>
      </div>
    {/if}
  </div>
  <OutlineRail {outline} />
</div>