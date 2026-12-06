// Which code blocks in the docs corpus are Rust, and are they declared?
//
// One module, two callers: `lint-content.mjs` uses it to fail a Rust block that
// forgot its language class, and the annotating script uses it to decide what to
// mark. Keeping the rule in one place is the whole point — an earlier version had
// the linter's threshold and the annotator's scan disagree, and the mismatch had
// to be papered over with a hand-written exception list.
//
// Why not Prism itself: Prism only tokenises what is already labelled, so it
// cannot answer "should this block have been labelled". This is a classification
// heuristic for the corpus, not a parser. It is tuned to the two error costs that
// matter here:
//
//   - a Rust block left unannotated is *invisible* — it stays monotone and
//     nothing else complains, so a miss is silent;
//   - a curl/JSON/HTTP block wrongly annotated gets Prism's Rust grammar applied
//     to it, which mangles the colours on a block readers scan constantly, so a
//     false positive is loud and ugly.
//
// Both mistakes are bad, which is why the rule is a positive list of Rust-only
// shapes plus a negative list of the non-Rust shapes this corpus actually
// contains, rather than a single "looks like code" test.

/**
 * Shapes that appear in Rust and essentially nowhere else in this corpus.
 *
 * Deliberately *not* included: `fn ` (appears in prose and in JS arrow docs),
 * `match ` (a JSON key in `api-rules-and-filters`), `impl ` (inside
 * `SimpleResolver`), and `struct ` (English word). Those were the tokens that
 * made an earlier threshold misfire; what is left are unambiguous.
 */
const RUST_SHAPES = [
  /\blet\s+(?:mut\s+)?\w+\s*[:=]/, // let x = / let x: T =
  /\buse\s+(?:std|crate|super|ferrobase\w*)::/, // Rust path imports
  /#\[[a-z_]+/, // attribute macros: #[hook], #[route]
  /\bpub\s+(?:async\s+)?(?:fn|struct|enum|trait|const|static|mod)\b/,
  /\b(?:async\s+)?fn\s+\w+\s*[<(]/, // fn name( / fn name<
  /\bimpl\s+(?:<[^>]+>\s*)?[A-Z]\w*/, // impl Plugin / impl<T> Foo
  /\btracing::[a-z]+!/, // tracing::info!(…) — Ferrobase's own logging
  /\.await\b/,
  /->\s*(?:Result|Option|impl)\b/,
  /\bapp\.(?:collections|storage|settings|record_service|hooks)\(\)/ // the App surface
];

/**
 * Shapes that mark a block as *not* Rust even if a Rust shape appears in it.
 * Kept narrow on purpose: each entry is something the corpus really contains,
 * and each was added after being observed to misfire.
 */
const NON_RUST_SHAPES = [
  /^\s*(?:curl|npm|npx|sudo|docker|git|brew|make|cd|ls|find|go|sh)\b/m, // shell
  /^\s*(?:GET|POST|PATCH|PUT|DELETE|HEAD|OPTIONS)\s+\//m, // raw HTTP requests
  /^\s*[{[]\s*$/m, // a bare JSON body
  /\bimport\s+\w+\s+from\s+["']/, // JS/TS module import
  /\bnew\s+[A-Z]\w*\(/, // JS `new PocketBase(`
  /\bpb\.\w+\(/, // PocketBase JS SDK calls
  // SQL only at the *start* of the block: a Rust sample can embed
  // `app.execute("UPDATE `users` …")`, and an unanchored pattern vetoed it.
  /^\s*(?:SELECT|INSERT|UPDATE|DELETE|CREATE|ALTER|DROP)\b[\s\S]*?;/i, // SQL
  /^\s*(?:<!DOCTYPE|<html|<div|<table)/im // markup
];

/** Decode the entities the corpus writes, so a rule can match real characters. */
function decode(text) {
  return text
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/&quot;/g, '"')
    .replace(/&#x27;|&#39;/g, "'")
    .replace(/&nbsp;/g, ' ')
    .replace(/&amp;/g, '&');
}

/**
 * Does this block read as Rust?
 *
 * @param {string} text raw block text (entities still encoded is fine)
 * @returns {{ rust: boolean, hits: string[], veto: string | null }}
 */
export function classifyBlock(text) {
  const source = decode(typeof text === 'string' ? text : '');
  const veto = NON_RUST_SHAPES.find((shape) => shape.test(source));
  if (veto) return { rust: false, hits: [], veto: String(veto) };
  const hits = RUST_SHAPES.filter((shape) => shape.test(source)).map(String);
  return { rust: hits.length > 0, hits, veto: null };
}

/**
 * Does the given attribute string declare a language Prism will act on?
 *
 * Prism's own selector is `code[class*="language-"], code[class*="lang-"]` and
 * its `getLanguage` reads `/lang(?:uage)?-([\w-]+)/`, so it matches
 * `x-language-rust` and `language-rust-extra` too — but the *token* it extracts
 * for the former is `none` and for the latter is `rust-extra`, neither of which
 * is a grammar. A lint that accepted those would bless a class that highlights
 * nothing. So this requires a whitespace-delimited class whose whole value is
 * `language-rust` or `lang-rust`.
 *
 * @param {string} attrs the `<code>` (or `<pre>`) attribute string, with `class="…"`
 * @returns {boolean}
 */
export function declaresRust(attrs) {
  const match = /\bclass\s*=\s*"([^"]*)"/i.exec(typeof attrs === 'string' ? attrs : '');
  if (!match) return false;
  return match[1]
    .split(/\s+/)
    .filter(Boolean)
    .some((token) => token === 'language-rust' || token === 'lang-rust');
}

/** The `<pre>`/`<code>` walk shared by both callers. */
const PRE_BLOCK = /<pre\b([^>]*)>([\s\S]*?)<\/pre>/g;
const CODE_CHILD = /^\s*<code\b([^>]*)>([\s\S]*?)<\/code>/;

/**
 * Every code block in a body, with its classification.
 *
 * `index` counts only `<pre>` elements that actually wrap a `<code>`, so a
 * message can say "block 5" and a human counts the same thing when they open
 * the file.
 *
 * @param {string} body
 * @returns {{ index: number, line: number, preAttrs: string, codeAttrs: string,
 *             text: string, declared: boolean, rust: boolean, hits: string[] }[]}
 */
export function scanBlocks(body) {
  const source = typeof body === 'string' ? body : '';
  const out = [];
  let index = 0;
  for (const match of source.matchAll(PRE_BLOCK)) {
    const code = CODE_CHILD.exec(match[2]);
    if (!code) continue;
    index += 1;
    // 1-based line of the opening `<pre>`, so a message can be located in an editor.
    const line = source.slice(0, match.index).split('\n').length;
    const verdict = classifyBlock(code[2]);
    out.push({
      index,
      line,
      preAttrs: match[1],
      codeAttrs: code[1],
      text: code[2],
      // A class on the `<pre>` counts too: Prism highlights `[class*="language-"] code`.
      declared: declaresRust(code[1]) || declaresRust(match[1]),
      rust: verdict.rust,
      hits: verdict.hits
    });
  }
  return out;
}
