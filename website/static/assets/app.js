/* Ferrobase docs: client-side search over the generated page index
   (window.FERROBASE_DOCS in search-index.js), landing-page tabs, and Rust
   syntax highlighting for blocks the content files explicitly mark. */
(function () {
  "use strict";

  // --- Rust syntax highlighting (ADR 0011) ---------------------------------
  //
  // The engine is vendored next to this file as prism-core.min.js +
  // prism-rust.min.js. Prism has no auto-detection in this setup on purpose:
  // only a `<code class="language-rust">` is highlighted, and Prism's own
  // selector (`code[class*="language-"]`) means every other block — curl, JSON,
  // HTTP — keeps the exact DOM the build produced. A language Prism has no
  // grammar for is left encoded-but-untokenised, which is still the original
  // text once inserted.
  //
  // Runs synchronously in the same parse turn as the rest of this file: the
  // `data-manual` attribute on the core script disables Prism's DOMContentLoaded
  // handler, so this is the only place highlighting is triggered.
  //
  // Degradation: a missing or blocked Prism (CSP, old browser, the script tag
  // removed) leaves `window.Prism` undefined. Nothing below runs, the blocks
  // stay plain monochrome HTML, and every other behaviour in this file is
  // untouched. That is the whole fallback — no shim, no error surface, because
  // highlighting is decoration and must never break the page.
  (function highlightRust() {
    if (typeof window.Prism === "undefined" || !window.Prism) return;
    if (typeof window.Prism.highlightAllUnder !== "function") return;
    try {
      window.Prism.highlightAllUnder(document);
    } catch (error) {
      // A single malformed block must not take the rest of the page with it:
      // Prism throws on a grammar mismatch mid-insert. Failing quiet keeps the
      // search box, drawers and outline working on a page whose code sample is
      // unusual.
      if (window.console && window.console.warn) {
        window.console.warn("highlight: skipped Rust code blocks", error);
      }
    }
  })();

  var base = document.body.getAttribute("data-base") || "";
  var docs = window.FERROBASE_DOCS || [];

  function escapeHtml(value) {
    return String(value).replace(/[&<>"']/g, function (ch) {
      return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[ch];
    });
  }

  function search(query) {
    var q = query.trim().toLowerCase();
    if (q.length < 2) return [];
    var out = [];
    docs.forEach(function (page) {
      if (page.t.toLowerCase().indexOf(q) !== -1) {
        out.push({ title: page.t, section: "", href: base + page.u });
      }
      (page.s || []).forEach(function (section) {
        if (section.t.toLowerCase().indexOf(q) !== -1) {
          out.push({
            title: page.t,
            section: section.t,
            href: base + page.u + "#" + section.a,
          });
        }
      });
    });
    return out.slice(0, 12);
  }

  function render(results, query) {
    if (!query.trim() || query.trim().length < 2) {
      results.hidden = true;
      results.innerHTML = "";
      return;
    }
    var matches = search(query);
    results.hidden = false;
    if (!matches.length) {
      results.innerHTML =
        '<div class="search-empty">No documentation matches "' +
        escapeHtml(query) +
        '".</div>';
      return;
    }
    results.innerHTML = matches
      .map(function (item, index) {
        var subtitle = item.section
          ? '<span class="r-section">' + escapeHtml(item.section) + "</span>"
          : "";
        return (
          '<a class="search-result' +
          (index === 0 ? " active" : "") +
          '" href="' + item.href + '">' +
          '<span class="r-title">' + escapeHtml(item.title) + "</span>" +
          subtitle +
          "</a>"
        );
      })
      .join("");
  }

  var form = document.querySelector("[data-search]");
  if (form) {
    var input = form.querySelector("input");
    var results = form.querySelector(".search-results");

    input.addEventListener("input", function () {
      render(results, input.value);
    });
    input.addEventListener("focus", function () {
      if (input.value.trim().length >= 2) render(results, input.value);
    });
    form.addEventListener("submit", function (event) {
      event.preventDefault();
      var first = results.querySelector(".search-result");
      if (first) window.location.href = first.getAttribute("href");
    });
    input.addEventListener("keydown", function (event) {
      var items = Array.prototype.slice.call(results.querySelectorAll(".search-result"));
      var active = results.querySelector(".search-result.active");
      var index = items.indexOf(active);
      if (event.key === "ArrowDown" && items.length) {
        event.preventDefault();
        if (active) active.classList.remove("active");
        index = (index + 1) % items.length;
        items[index].classList.add("active");
        items[index].scrollIntoView({ block: "nearest" });
      } else if (event.key === "ArrowUp" && items.length) {
        event.preventDefault();
        if (active) active.classList.remove("active");
        index = index <= 0 ? items.length - 1 : index - 1;
        items[index].classList.add("active");
        items[index].scrollIntoView({ block: "nearest" });
      } else if (event.key === "Escape") {
        results.hidden = true;
        input.blur();
      }
    });
    document.addEventListener("click", function (event) {
      if (!form.contains(event.target)) results.hidden = true;
    });
  }

  var tabButtons = document.querySelectorAll("[data-tab]");
  if (tabButtons.length) {
    tabButtons.forEach(function (button) {
      button.addEventListener("click", function () {
        var target = button.getAttribute("data-tab");
        tabButtons.forEach(function (other) {
          var on = other === button;
          other.classList.toggle("active", on);
          other.setAttribute("aria-selected", on ? "true" : "false");
        });
        document.querySelectorAll("[data-panel]").forEach(function (panel) {
          panel.hidden = panel.getAttribute("data-panel") !== target;
        });
      });
    });
  }

  // --- docs navigation ------------------------------------------------------
  //
  // Drawers are native <details>, so opening them needs no JavaScript. These
  // three behaviours are what the static markup cannot express:
  //
  // 1. opening a drawer writes its anchor into the URL — the same thing
  //    PocketBase's Accordion component does on expand;
  // 2. landing on an anchor that sits inside a closed drawer opens it first
  //    (the search index links straight to section ids);
  // 3. the right-hand outline marks the section currently being read.

  document.querySelectorAll("details.drawer[data-anchor]").forEach(function (drawer) {
    drawer.addEventListener("toggle", function () {
      if (!drawer.open) return;
      var anchor = drawer.getAttribute("data-anchor");
      if (!anchor || !window.history || !window.history.replaceState) return;
      window.history.replaceState(null, "", "#" + anchor);
    });
  });

  function revealTarget() {
    var hash = window.location.hash.slice(1);
    if (!hash) return;
    var target = document.getElementById(hash);
    if (!target) return;
    var drawer = target.closest ? target.closest("details.drawer") : null;
    if (drawer && !drawer.open) drawer.open = true;
    // A drawer opened in this task has no layout during it; the scroll target
    // only exists on the next one.
    window.setTimeout(function () {
      target.scrollIntoView({ block: "start" });
    }, 0);
  }
  revealTarget();
  window.addEventListener("hashchange", revealTarget);

  var outlineLinks = Array.prototype.slice.call(
    document.querySelectorAll(".page-outline .outline-link")
  );
  if (outlineLinks.length) {
    // The desktop rail and the narrow-screen drawer render the same ids, so
    // keep one ordered target list and match links by href: matching by node
    // identity would only ever highlight the mobile copy.
    var linkIds = [];
    var seenIds = Object.create(null);
    outlineLinks.forEach(function (link) {
      var id = (link.getAttribute("href") || "").replace(/^#/, "");
      if (id && !seenIds[id]) {
        seenIds[id] = true;
        linkIds.push(id);
      }
    });
    var outlineTargets = linkIds
      .map(function (id) {
        return document.getElementById(id);
      })
      .filter(Boolean);
    var currentId = "";

    var apply = function (id) {
      if (!id || id === currentId) return;
      currentId = id;
      outlineLinks.forEach(function (link) {
        var linkId = (link.getAttribute("href") || "").replace(/^#/, "");
        link.classList.toggle("current", linkId === currentId);
      });
    };

    // A short last section may never cross the observation band. At the bottom
    // of a scrolled page the last entry is what the reader is looking at.
    var atBottom = function () {
      return (
        window.scrollY > 0 &&
        window.innerHeight + window.scrollY >= document.documentElement.scrollHeight - 2
      );
    };

    // The heading being read is the first one visible in the band below the
    // fixed header. With nothing in the band (a long table between two
    // headings) fall back to the last heading above it, so scrolling up never
    // leaves the highlight stuck on a section the reader already left.
    var nearest = function (visible) {
      var i;
      for (i = 0; i < outlineTargets.length; i += 1) {
        if (visible[outlineTargets[i].id]) return outlineTargets[i].id;
      }
      var above = "";
      for (i = 0; i < outlineTargets.length; i += 1) {
        var target = outlineTargets[i];
        if (!target.getClientRects().length) continue;
        if (target.getBoundingClientRect().top <= 96) above = target.id;
      }
      return above || (outlineTargets.length ? outlineTargets[0].id : "");
    };

    if ("IntersectionObserver" in window) {
      var visible = Object.create(null);
      var observer = new IntersectionObserver(
        function (entries) {
          entries.forEach(function (entry) {
            if (entry.isIntersecting) visible[entry.target.id] = true;
            else delete visible[entry.target.id];
          });
          apply(nearest(visible));
        },
        // Band: starts under the fixed header, ends before the lower half.
        { rootMargin: "-96px 0px -55% 0px", threshold: 0 }
      );
      outlineTargets.forEach(function (target) {
        observer.observe(target);
      });
      apply(outlineTargets.length ? outlineTargets[0].id : "");
      window.addEventListener(
        "scroll",
        function () {
          if (atBottom()) apply(outlineTargets[outlineTargets.length - 1].id);
        },
        { passive: true }
      );
    } else {
      // Older browsers: the same rule from scroll math, rAF-throttled.
      var ticking = false;
      var highlight = function () {
        ticking = false;
        apply(nearest(Object.create(null)));
      };
      var schedule = function () {
        if (ticking) return;
        ticking = true;
        window.requestAnimationFrame(highlight);
      };
      window.addEventListener("scroll", schedule, { passive: true });
      window.addEventListener("resize", schedule);
      highlight();
    }
  }
})();
