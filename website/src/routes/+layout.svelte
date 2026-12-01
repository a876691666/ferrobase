<script>
  import { page } from '$app/stores';
  import Header from '$lib/components/Header.svelte';
  import Footer from '$lib/components/Footer.svelte';

  $: onDocs = $page.url.pathname.includes('/docs');
</script>

<div class="page-body">
  <Header {onDocs} />
  <slot />
  <Footer />
</div>
