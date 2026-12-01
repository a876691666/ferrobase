<script>
  import { page } from '$app/stores';
  import Sidebar from '$lib/components/Sidebar.svelte';

  $: current = $page.params.slug ?? '';
</script>

<main class="page-content-wrapper">
  <Sidebar {current} />
  <div class="page-content" id="content">
    <slot />
  </div>
</main>
