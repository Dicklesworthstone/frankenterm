const $ = (selector, root = document) => root.querySelector(selector);
const $$ = (selector, root = document) => [...root.querySelectorAll(selector)];

function el(tag, attributes = {}, ...children) {
  const node = document.createElement(tag);
  for (const [name, value] of Object.entries(attributes))
    if (value !== undefined && value !== false) node.setAttribute(name, value === true ? "" : value);
  node.append(...children.filter((c) => c !== undefined));
  return node;
}
const SEARCH_ICON =
  '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true"><circle cx="11" cy="11" r="7"/><path d="m20 20-3.6-3.6"/></svg>';

/* ---------- Header ---------- */
const bar = $(".progress i");
let queued = 0;
function scrolled() {
  queued = 0;
  document.body.classList.toggle("scrolled", scrollY > 24);
  const room = document.documentElement.scrollHeight - innerHeight;
  if (bar) bar.style.transform = `scaleX(${room > 0 ? Math.min(1, scrollY / room) : 0})`;
}
addEventListener("scroll", () => (queued ||= requestAnimationFrame(scrolled)), { passive: true });
scrolled();

const menu = $(".menu");
if (menu) {
  addEventListener("click", (event) => {
    if (menu.open && (!menu.contains(event.target) || event.target.closest("a"))) menu.open = false;
  });
  addEventListener("keydown", (event) => {
    if (event.key !== "Escape" || !menu.open) return;
    menu.open = false;
    $("summary", menu).focus();
  });
}

/* ---------- Search engine ---------- */
let engine;
let attempts = 0;
// Some browsers remember a failed module fetch for the life of the page, so each retry asks for a new address.
function pagefind() {
  engine ??= import(`/pagefind/pagefind.js${attempts ? `?r=${attempts}` : ""}`).then(async (module) => {
    await module.options({ excerptLength: 24 });
    await module.init();
    return module;
  });
  return engine;
}
async function find(term) {
  try {
    const module = await pagefind();
    const response = await module.search(term);
    return response.results;
  } catch (error) {
    engine = undefined;
    attempts++;
    throw error;
  }
}
async function load(results, from, to) {
  try {
    return await Promise.all(results.slice(from, to).map((r) => r.data()));
  } catch (error) {
    engine = undefined;
    attempts++;
    throw error;
  }
}
let headings;
const jumps = () =>
  (headings ??= fetch("/jump.json")
    .then((r) => (r.ok ? r.json() : Promise.reject(Error(r.statusText))))
    .catch(() => {
      headings = undefined;
      return { sections: [] };
    }));
/** Pages and headings whose title the term names: "robot mode", "wait-for", "TOON". */
async function direct(term, limit) {
  const { sections } = await jumps();
  const clean = term.toLowerCase();
  if (clean.length < 2) return [];
  const scored = [];
  for (const [label, title, url] of sections) {
    const t = title.toLowerCase();
    const score = t === clean ? 4 : t.startsWith(clean) ? 2 : t.includes(clean) ? 1 : 0;
    // A whole page outranks one of its headings with the same title.
    if (score) scored.push({ score: score + (url.includes("#") ? 0 : 0.5) + 1 / title.length, label, title, url });
  }
  return scored.sort((a, b) => b.score - a.score).slice(0, limit);
}
const place = () => "Docs";
/** Pagefind escapes the source text and wraps matching words in mark elements. */
function excerpt(html) {
  const fragment = document.createDocumentFragment();
  const decoder = document.createElement("textarea");
  let parent = fragment;
  for (const part of html.split(/(<\/?mark>)/i)) {
    if (part === "<mark>") {
      parent = document.createElement("mark");
      fragment.append(parent);
    } else if (part === "</mark>") parent = fragment;
    else {
      decoder.innerHTML = part.replaceAll("<", "&lt;").replaceAll(">", "&gt;");
      parent.append(document.createTextNode(decoder.value));
    }
  }
  return fragment;
}
function hit(doc) {
  const best = doc.sub_results?.[0];
  const heading = best?.title && best.title !== doc.meta.title ? best.title : doc.meta.title;
  const text = el("p");
  text.append(excerpt(best?.excerpt || doc.excerpt));
  return el(
    "a",
    { class: "hit", href: best?.url || doc.url },
    el("span", { class: "where" }, el("b", {}, place(doc.url)), el("span", {}, doc.meta.title)),
    el("strong", {}, heading),
    text,
  );
}
const jump = (j) =>
  el("a", { class: "hit", href: j.url }, el("span", { class: "where" }, el("b", {}, j.label), el("span", {}, j.url.includes("#") ? "Heading" : "Page")), el("strong", {}, j.title));
const FAILED = "The search index could not be fetched.";
/** What to do when the index did not load. `said` leaves out the sentence where a status line already says it. */
function failure(retry, said = false) {
  const again = el("button", { type: "button", class: "btn sm go" }, "Try again");
  again.addEventListener("click", retry);
  const reload = el("button", { type: "button", class: "btn sm" }, "Reload the page");
  reload.addEventListener("click", () => location.reload());
  return el("div", { class: "note" }, said ? undefined : el("p", {}, FAILED), el("div", { class: "btnrow" }, again, reload));
}

/* ---------- Palette ---------- */
let palette;
function buildPalette() {
  const input = el("input", {
    type: "search",
    "aria-label": "Search the docs",
    role: "combobox",
    "aria-expanded": "false",
    "aria-controls": "palette-hits",
    "aria-autocomplete": "list",
    placeholder: matchMedia("(max-width: 599px)").matches ? "Search the docs" : "Search the docs: a command, a flag, a rule ID",
    autocomplete: "off",
    spellcheck: "false",
    maxlength: "240",
  });
  // The listbox holds only the results; notes, suggestions and the retry buttons sit after it.
  const list = el("div", { id: "palette-hits", role: "listbox", "aria-label": "Results" });
  const extra = el("div");
  const hits = el("div", { class: "hits" }, list, extra);
  const all = el("a", { href: "/search/" }, "All results");
  const q = el("div", { class: "q" });
  q.innerHTML = SEARCH_ICON;
  q.append(input);
  const close = el("button", { type: "button", class: "esc", "aria-label": "Close search" }, matchMedia("(hover: none)").matches ? "Close" : "Esc");
  q.append(close);
  const key = (k, what) => el("span", {}, el("kbd", {}, k), ` ${what}`);
  const dialog = el(
    "dialog",
    { class: "palette", "aria-label": "Search the docs" },
    q,
    hits,
    el("div", { class: "keys" }, key("↑ ↓", "choose"), key("↵", "open"), all),
  );
  document.body.append(dialog);
  let revision = 0;
  let timer = 0;
  let active = -1;
  // The query the listed results answer. Until the list catches up with the field, Enter opens the search page.
  let listed = "";
  const options = () => $$(".hit", list);
  const choose = (i) => {
    const all = options();
    if (!all.length) return;
    active = (i + all.length) % all.length;
    all.forEach((o, j) => o.setAttribute("aria-selected", String(j === active)));
    input.setAttribute("aria-activedescendant", all[active].id);
    all[active].scrollIntoView({ block: "nearest" });
  };
  const unselect = () => {
    active = -1;
    for (const o of options()) o.setAttribute("aria-selected", "false");
    input.removeAttribute("aria-activedescendant");
  };
  /** Shows results for `term`, keeping the chosen one chosen when it is still listed. */
  const show = (nodes, term = "") => {
    const kept = options()[active]?.getAttribute("href");
    const found = nodes.filter((n) => n.classList?.contains("hit"));
    list.replaceChildren(...found);
    extra.replaceChildren(...nodes.filter((n) => !found.includes(n)));
    listed = term;
    found.forEach((o, i) => {
      o.id = `hit-${i}`;
      o.setAttribute("role", "option");
      o.setAttribute("aria-selected", "false");
      o.tabIndex = -1;
      o.addEventListener("pointermove", () => {
        if (active !== i) choose(i);
      });
    });
    input.setAttribute("aria-expanded", String(found.length > 0));
    unselect();
    if (found.length) choose(Math.max(0, found.findIndex((o) => o.getAttribute("href") === kept)));
  };
  const idle = () => {
    const row = el("div", { class: "suggest" });
    for (const term of ["wait-for", "auto-handle", "TOON", "approval", "compaction", "operating envelope", "redaction", "MCP"]) {
      const b = el("button", { type: "button" }, term);
      b.addEventListener("click", () => {
        input.value = term;
        input.focus();
        run();
      });
      row.append(b);
    }
    show([el("p", { class: "note" }, "Every page and heading of the documentation."), row]);
  };
  async function search(term, mine) {
    const quick = (await direct(term, 4)).map(jump);
    if (mine !== revision) return;
    show(quick.length ? quick : [el("p", { class: "note" }, "Searching…")], term);
    try {
      const results = await find(term);
      const docs = await load(results, 0, 10);
      if (mine !== revision) return;
      const nodes = [...quick, ...docs.map(hit)];
      show(nodes.length ? nodes : [el("p", { class: "note" }, "Nothing matches. Try a shorter phrase.")], term);
    } catch {
      if (mine === revision) show([...quick, failure(run)], term);
    }
  }
  function run() {
    const term = input.value.trim();
    const mine = ++revision;
    clearTimeout(timer);
    all.href = term ? `/search/?q=${encodeURIComponent(term)}` : "/search/";
    // What is listed now answers an older query: nothing in it is chosen until the new results arrive.
    unselect();
    if (!term) return idle();
    timer = setTimeout(() => search(term, mine), 130);
  }
  input.addEventListener("input", run);
  input.addEventListener("keydown", (e) => {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      choose(active + (e.key === "ArrowDown" ? 1 : -1));
    } else if (e.key === "Escape") {
      // A search field takes the first Escape for itself and only clears its text.
      e.preventDefault();
      dialog.close();
    } else if (e.key === "Enter") {
      e.preventDefault();
      const term = input.value.trim();
      const target = term === listed ? options()[active] : undefined;
      if (target) target.click();
      else if (term) location.assign(all.href);
    }
  });
  list.addEventListener("click", (e) => {
    if (e.target.closest(".hit")) dialog.close();
  });
  close.addEventListener("click", () => dialog.close());
  dialog.addEventListener("click", (e) => {
    if (e.target === dialog) dialog.close();
  });
  idle();
  return { dialog, input };
}
function openPalette() {
  palette ??= buildPalette();
  if (palette.dialog.open) return;
  palette.dialog.showModal();
  palette.input.focus();
  palette.input.select();
  void jumps();
}
const query = $("#query");
for (const link of $$("[data-palette]"))
  link.addEventListener("click", (e) => {
    if (e.metaKey || e.ctrlKey || e.shiftKey || e.button) return;
    e.preventDefault();
    if (query) query.focus();
    else openPalette();
  });
addEventListener("keydown", (e) => {
  const slash = e.key === "/" && !e.altKey && !e.metaKey && !e.ctrlKey && !e.shiftKey;
  const k = e.key.toLowerCase() === "k" && (e.metaKey || e.ctrlKey) && !e.altKey && !e.shiftKey;
  if (!slash && !k) return;
  if (slash && e.target.closest?.("input, textarea, select, [contenteditable]")) return;
  e.preventDefault();
  if (query) query.focus();
  else openPalette();
});

/* ---------- Search page ---------- */
if (query) {
  const results = $("#results");
  const status = $("#status");
  let revision = 0;
  let timer = 0;
  async function search(term, mine) {
    if (!term) return;
    try {
      const quick = (await direct(term, 3)).map(jump);
      const list = await find(term);
      if (mine !== revision) return;
      results.replaceChildren(...quick);
      let offset = 0;
      // Pagefind answers with pages; each shows the section of it that matches best.
      const more = async () => {
        const docs = await load(list, offset, offset + 12);
        if (mine !== revision) return;
        const added = docs.map(hit);
        results.append(...added);
        offset += docs.length;
        status.textContent = list.length
          ? `${offset} of ${list.length} matching ${list.length === 1 ? "page" : "pages"}`
          : "No matching pages. Try a shorter phrase, or browse the library.";
        if (offset < list.length) {
          const button = el("button", { type: "button", class: "btn" }, "Show more");
          button.addEventListener("click", () => {
            button.remove();
            // The button goes, so focus moves to the first of the results it brought.
            more()
              .then((first) => first?.focus())
              .catch(() => fail(mine));
          });
          results.append(button);
        }
        return added[0];
      };
      await more();
    } catch {
      fail(mine);
    }
  }
  function fail(mine) {
    if (mine !== revision) return;
    status.textContent = FAILED;
    results.replaceChildren(failure(() => update(true), true));
  }
  function update(now = false) {
    const term = query.value.trim();
    const mine = ++revision;
    clearTimeout(timer);
    if (!term) results.replaceChildren();
    status.textContent = term ? "Searching…" : "";
    if (now) void search(term, mine);
    else timer = setTimeout(() => search(term, mine), 160);
  }
  function remember() {
    const url = new URL(location.href);
    if (query.value.trim()) url.searchParams.set("q", query.value.trim());
    else url.searchParams.delete("q");
    history.replaceState(null, "", url);
  }
  query.addEventListener("input", () => {
    remember();
    update();
  });
  query.form.addEventListener("submit", (e) => {
    e.preventDefault();
    remember();
    update(true);
  });
  const restore = () => {
    query.value = new URL(location.href).searchParams.get("q") ?? "";
    update(true);
  };
  addEventListener("popstate", restore);
  restore();
}

/* ---------- Library ---------- */
const filter = $("[data-filter]");
if (filter) {
  filter.hidden = false;
  const input = $("input", filter);
  const output = $("output", filter);
  const cards = $$(".card").map((card) => ({ card, text: card.textContent.toLowerCase() }));
  input.addEventListener("input", () => {
    const words = input.value.toLowerCase().split(/\s+/).filter(Boolean);
    let shown = 0;
    for (const { card, text } of cards) {
      const on = words.every((w) => text.includes(w));
      card.hidden = !on;
      if (on) shown++;
    }
    for (const shelf of $$(".shelf")) shelf.hidden = !$(".card:not([hidden])", shelf);
    output.textContent = words.length ? `${shown} of ${cards.length}` : `${cards.length}`;
  });
}

/* ---------- Reader ---------- */
const article = $(".reading");
if (article) {
  for (const button of $$(".code .copy")) {
    button.hidden = false;
    let reset = 0;
    button.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText($("code", button.parentElement).textContent);
        button.textContent = "Copied";
      } catch {
        button.textContent = "Copy failed";
      }
      clearTimeout(reset);
      reset = setTimeout(() => (button.textContent = "Copy"), 1600);
    });
  }

  // Contents: the section being read, kept in view inside its rail.
  const rail = $(".rail.toc");
  const links = rail ? $$("a", rail) : [];
  const marks = links.map((a) => document.getElementById(decodeURIComponent(a.hash.slice(1))));
  let now = -1;
  let waiting = 0;
  const follow = () => {
    waiting = 0;
    let i = -1;
    for (let j = 0; j < marks.length; j++) {
      if (!marks[j] || marks[j].getBoundingClientRect().top > 150) break;
      i = j;
    }
    if (i === now) return;
    links[now]?.removeAttribute("aria-current");
    links[i]?.setAttribute("aria-current", "true");
    now = i;
    if (i >= 0) keep(rail, links[i]);
  };
  const keep = (box, link) => {
    const b = box.getBoundingClientRect();
    const l = link.getBoundingClientRect();
    if (l.top < b.top + 40 || l.bottom > b.bottom - 60) box.scrollTop += l.top - b.top - b.height * 0.35;
  };
  if (links.length) {
    addEventListener("scroll", () => (waiting ||= requestAnimationFrame(follow)), { passive: true });
    follow();
  }
  const part = $(".rail.part");
  const here = part && $("[aria-current]", part);
  if (here) keep(part, here);

  // Phones: the contents in a sheet above the dock.
  let sheet;
  for (const opener of $$("[data-sheet]"))
    opener.addEventListener("click", (e) => {
      e.preventDefault();
      if (!sheet) {
        const nav = el("nav", { "aria-label": "Contents" });
        for (const [title, from] of [
          ["On this page", ".inline-toc > div"],
          [$(".rail.part .micro")?.textContent ?? "", ".rail.part nav"],
        ]) {
          const source = $(from);
          if (!source) continue;
          nav.append(el("p", { class: "micro" }, title), ...$$("a", source).map((a) => a.cloneNode(true)));
        }
        const close = el("button", { type: "button", class: "btn sm" }, "Close");
        sheet = el("dialog", { class: "sheet", "aria-label": "Contents" }, el("header", {}, "Contents", close), nav);
        close.addEventListener("click", () => sheet.close());
        sheet.addEventListener("click", (event) => {
          if (event.target === sheet || event.target.closest("a")) sheet.close();
        });
        document.body.append(sheet);
      }
      sheet.showModal();
    });
}
