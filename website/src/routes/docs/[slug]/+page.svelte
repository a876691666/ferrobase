<script>
  import DocsArticle from '$lib/components/DocsArticle.svelte';

  export let data;
</script>

<DocsArticle pageData={data.pageData} next={data.next} />
