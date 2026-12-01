<script>
  import DocsArticle from '$lib/components/DocsArticle.svelte';
  import { pages } from '$lib/content/pages.js';

  const index = pages.findIndex((p) => p.slug === '');
  const pageData = pages[index];
  const next = pages[index + 1] ?? null;
</script>

<DocsArticle {pageData} {next} />
