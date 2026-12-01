import { error } from '@sveltejs/kit';
import { pages } from '$lib/content/pages.js';

export const prerender = true;

export function entries() {
  return pages.filter((p) => p.slug).map((p) => ({ slug: p.slug }));
}

export function load({ params }) {
  const index = pages.findIndex((p) => p.slug === params.slug);
  if (index < 0) throw error(404, 'Not found');
  return { pageData: pages[index], next: pages[index + 1] ?? null };
}
