<script>
  // The page's heading map, rendered twice from the same `outline` prop:
  // a sticky right-hand <nav> on desktop and a native <details> drawer under
  // 1080px. The entries themselves are derived by `outlineFor()` in
  // $lib/toc.js, never here — one extractor feeds the rail, the drawers and
  // the search index, and this component stays a pure view so
  // tools/site/test-outline.mjs can pin its markup without a build.
  //
  // Why a real <details> below the breakpoint: the site is `csr = false` and
  // has no client runtime of its own, so a reader without JS must still be able
  // to open the list. The browser supplies the toggle, the focus and the
  // keyboard handling; no script participates.
  //
  // No path-helper import on purpose: every href is a same-page `#id` anchor,
  // and prefixing those with the deploy base would break in-page navigation.
  //
  // 04's app.js queries `.page-outline .outline-link` and toggles `.current`
  // plus reads `data-folded`; those names are the contract, not decoration.
  export let outline = [];
</script>

{#if outline.length > 0}
  <aside class="page-outline">
    <nav class="outline-desktop" aria-label="On this page">
      <p class="outline-title">On this page</p>
      <ul class="outline-list">
        {#each outline as item (item.id)}
          <li
            class="outline-item"
            class:outline-h2={item.level === 2}
            class:outline-h3={item.level === 3}
          >
            <a class="outline-link" href="#{item.id}" data-folded={item.folded}>{item.label}</a>
          </li>
        {/each}
      </ul>
    </nav>

    <details class="outline-mobile">
      <summary>On this page</summary>
      <ul class="outline-list">
        {#each outline as item (item.id)}
          <li
            class="outline-item"
            class:outline-h2={item.level === 2}
            class:outline-h3={item.level === 3}
          >
            <a class="outline-link" href="#{item.id}" data-folded={item.folded}>{item.label}</a>
          </li>
        {/each}
      </ul>
    </details>
  </aside>
{/if}

<style>
  /* 200px is the column the docs layout gives the rail (spec D5); stating it
     here keeps the component usable on its own. `align-self: stretch` is what
     gives the sticky nav room to travel down the article. */
  .page-outline {
    flex: 0 0 200px;
    width: 200px;
    align-self: stretch;
    font-size: 0.86rem;
  }

  /* Sticky below the fixed header, never behind it. The cap plus the scroll
     keeps a pathological outline reachable instead of clipping it. */
  .outline-desktop {
    position: sticky;
    top: calc(var(--header-h) + 28px);
    max-height: calc(100vh - var(--header-h) - 56px);
    overflow-y: auto;
  }

  .outline-title {
    margin: 0 0 10px;
    color: var(--hint);
    font-size: 0.72rem;
    font-weight: 700;
    letter-spacing: 0.08em;
    text-transform: uppercase;
  }

  .outline-mobile {
    display: none;
  }

  .outline-list {
    margin: 0;
    padding: 0;
    list-style: none;
  }

  .outline-item {
    margin: 0 0 3px;
    line-height: 1.4;
  }

  .outline-link {
    display: block;
    padding: 2px 0;
    color: var(--hint);
    text-decoration: none;
  }

  .outline-link:hover {
    color: var(--txt);
    text-decoration: underline;
  }

  /* A folded section is one entry here (outlineFor() hides its children), so
     the row needs a marker that tells the reader the section is collapsible.
     Every row reserves the caret slot; only folded rows reveal it, which keeps
     the labels of folded and unfolded h2s aligned. */
  .outline-link::before {
    content: "▸";
    display: inline-block;
    width: 12px;
    visibility: hidden;
    color: var(--hint);
    font-size: 0.72em;
    vertical-align: 1px;
  }

  .outline-link[data-folded='true']::before {
    visibility: visible;
  }

  .outline-link[data-folded='true'] {
    color: var(--txt);
    font-weight: 600;
  }

  /* h3 entries sit under their h2. */
  .outline-h3 .outline-link {
    padding-left: 14px;
  }

  /* app.js adds this at runtime; :global is how Svelte is told the class is
     not statically visible in the markup, so the rule survives pruning. */
  :global(.page-outline .outline-link.current) {
    color: var(--accent);
    font-weight: 600;
  }

  /* Same 1080px breakpoint as site.css and the docs grid: the rail is a
     top-of-article <details> instead of a column. Deliberately no max-height
     or overflow here — an open drawer must show all of its entries, not a
     clipped subset. */
  @media (max-width: 1080px) {
    .page-outline {
      flex: 0 0 100%;
      width: 100%;
      align-self: auto;
    }

    .outline-desktop {
      display: none;
    }

    .outline-mobile {
      display: block;
      margin: 0 0 26px;
      padding: 10px 14px;
      border: 1px solid var(--line-soft);
      border-left: 3px solid var(--accent-line);
      border-radius: 6px;
      background: var(--base);
    }

    .outline-mobile summary {
      color: var(--hint);
      font-size: 0.78rem;
      font-weight: 700;
      letter-spacing: 0.06em;
      text-transform: uppercase;
      cursor: pointer;
    }

    .outline-mobile[open] summary {
      margin-bottom: 10px;
    }
  }
</style>