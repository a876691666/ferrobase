<script>
  import { base } from '$app/paths';
  import { icons } from '$lib/icons.js';

  export let pageData;
  export let next = null;

  // "On this page" — every mature docs site we measured (PocketBase, Supabase,
  // Hasura) gives the reader the shape of a long page before scrolling it. Some
  // pages here are a thousand lines, so the headings are the only map.
  //
  // Derived from the rendered body rather than authored per page: the headings
  // already exist and already carry ids (they are the link targets), so a second
  // hand-maintained list would only drift out of date.
  const HEADING = /<h([23])\b[^>]*\bid="([^"]+)"[^>]*>([\s\S]*?)<\/h\1>/g;
  const ENTITIES = {
    '&amp;': '&',
    '&lt;': '<',
    '&gt;': '>',
    '&quot;': '"',
    '&#x27;': "'",
    '&ndash;': '\u2013',
    '&mdash;': '\u2014',
    '&nbsp;': ' '
  };

  function headings(html) {
    const items = [];
    for (const match of html.matchAll(HEADING)) {
      let label = match[3].replace(/<[^>]+>/g, '');
      for (const [entity, char] of Object.entries(ENTITIES)) {
        label = label.split(entity).join(char);
      }
      label = label.trim();
      if (label) items.push({ level: Number(match[1]), id: match[2], label });
    }
    return items;
  }

  // Under four entries a list is noise: the page is already scannable.
  $: toc = (() => {
    const found = headings(pageData.body);
    return found.length >= 4 ? found : [];
  })();
</script>

<svelte:head>
  <title>{pageData.title} - Docs - Ferrobase</title>
  <meta name="description" content={pageData.description} />
</svelte:head>

<nav class="breadcrumbs" aria-label="Breadcrumb"><span class="breadcrumb-item">{pageData.breadcrumb}</span></nav>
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
<article class="content">{@html pageData.body}</article>
{#if next}
  <div class="docs-footer">
    <a class="btn btn-outline btn-next" href="{base}/docs/{next.slug}/">
      <span class="txt">Next: {next.title}</span>{@html icons.arrow}
    </a>
  </div>
{/if}
