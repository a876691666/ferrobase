/* Ferrobase docs: client-side search over the generated page index
   (window.FERROBASE_DOCS in search-index.js) plus landing-page tabs. */
(function () {
  "use strict";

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
})();
