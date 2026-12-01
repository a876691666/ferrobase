<script>
  import { base } from '$app/paths';
  import { icons } from '$lib/icons.js';
  import { site } from '$lib/site.js';

  const year = new Date().getFullYear();
</script>

<footer class="page-footer">
  <div class="wrapper">
    <div class="footer-primary">
      <nav class="footer-links" aria-label="Footer">
        <a href="{base}/docs/">{@html icons.book}<span>Documentation</span></a>
        <a href="{base}/docs/going-to-production/">Going to production</a>
        <a href="{base}/docs/api-records/">Web APIs</a>
        <a href={site.repo}>GitHub</a>
        <a href="{site.repo}/releases">Releases</a>
      </nav>
      <div class="footer-socials">
        <a class="btn btn-outline" href="{site.repo}/releases"><span class="txt">Download</span></a>
        <a
          class="btn btn-circle btn-secondary"
          href={site.repo}
          title="GitHub repository"
          aria-label="GitHub repository">{@html icons.github}</a
        >
      </div>
    </div>
    <div class="footer-secondary">
      <span>© {year} Ferrobase · The iron box for your data · MIT licensed</span>
      <span
        >PocketBase-compatible v{site.compat}, not affiliated with PocketBase ·
        <a href="{site.repo}/blob/master/THIRD_PARTY_NOTICES.md">Notices</a></span
      >
    </div>
  </div>
</footer>
