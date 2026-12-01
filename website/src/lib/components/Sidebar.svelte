<script>
  import { base } from '$app/paths';
  import { icons } from '$lib/icons.js';
  import { apiItems, faqItem, guideItems, productionItem, rustItems } from '$lib/site.js';

  export let current = '';
  $: inApi = current.startsWith('api-');
</script>

<aside class="page-sidebar highlight docs-sidebar">
  <div class="sidebar-content">
    <nav class="sidebar-list" aria-label="Documentation">
      <a class="list-item{current === '' ? ' active' : ''}" href="{base}/docs/">
        <span class="icon">{@html icons.home}</span><span class="txt">Introduction</span>
      </a>
      {#each guideItems as [slug, title], i}
        <a class="sub-list-item{current === slug ? ' active' : ''}" href="{base}/docs/{slug}/">
          <span class="tree-node">{i === guideItems.length - 1 ? '└' : '├'}</span>{title}
        </a>
      {/each}
      <a class="list-item{current === productionItem[0] ? ' active' : ''}" href="{base}/docs/{productionItem[0]}/">
        <span class="icon">{@html icons.check}</span><span class="txt">{productionItem[1]}</span>
      </a>
      <a class="list-item{current === faqItem[0] ? ' active' : ''}" href="{base}/docs/{faqItem[0]}/">
        <span class="icon">{@html icons.book}</span><span class="txt">{faqItem[1]}</span>
      </a>
      <a class="list-item" href="{base}/docs/api-records/">
        <span class="icon">{@html icons.file}</span><span class="txt">Web APIs reference</span>
      </a>
      {#if inApi}
        {#each apiItems as [slug, title], i}
          <a class="sub-list-item{current === slug ? ' active' : ''}" href="{base}/docs/{slug}/">
            <span class="tree-node">{i === apiItems.length - 1 ? '└' : '├'}</span>{title}
          </a>
        {/each}
      {/if}
    </nav>
    <div class="sidebar-bg-section">
      <span class="sidebar-tab">Extend with<br /><strong>Rust</strong></span>
      <div class="sidebar-list">
        {#each rustItems as [slug, title]}
          <a class="list-item{current === slug ? ' active' : ''}" href="{base}/docs/{slug}/">
            <span class="label-rust">Rust</span>{title}
          </a>
        {/each}
      </div>
    </div>
  </div>
</aside>
