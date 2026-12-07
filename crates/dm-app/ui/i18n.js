"use strict";

// ---------------------------------------------------------------------------
// Translations.
//
// The English text is the key: t("Pause") shows "Pause", or what the chosen language's
// catalogue has for it. A catalogue is ui/i18n/<code>.js, a JSON object handed to
// dmCatalogue(); dm's Rust side reads the same files (the tray, notifications). What a
// catalogue lacks shows in English.
//
//   t("Downloading {name}", { name })         named values; a {word} not given stays as is
//   tn(n, "{n} file", "{n} files", { ... })   plurals: the key is the second form, and a
//                                             catalogue gives { one, few, many, other }
//                                             as the language needs (Intl.PluralRules)
//   tc("menu", "Open")                        the same English with another meaning
//   N_("Pause"), NC_("filter", "Finished")    a table's label, marked as a key (with its
//                                             meaning, for NC_) and shown later with t()
//
// index.html is translated once, as the page loads (see translatePage): its text and its
// title, placeholder and aria-label attributes, outside elements marked translate="no";
// under an element with data-i18n-ctx="x", as tc("x", ...). A language change reloads the
// page.
// ---------------------------------------------------------------------------

const I18N = {
  /** The language shown, a catalogue's code ("en" has none: it is the keys). */
  lang: "en",
  /** Catalogues by code, as loaded. */
  cat: {},
  plural: new Intl.PluralRules("en"),
  numbers: {},
};

/** Called by each catalogue file. */
function dmCatalogue(code, entries) { I18N.cat[code] = entries; }

/** `text` with each {name} in `args` filled in. */
function i18nFill(text, args) {
  if (!args) return text;
  return text.replace(/\{([A-Za-z_][A-Za-z0-9_]*)\}/g, (m, k) => (Object.prototype.hasOwnProperty.call(args, k) ? String(args[k]) : m));
}

function i18nLookup(key) {
  if (I18N.lang === "en") return undefined;
  const c = I18N.cat[I18N.lang];
  return c && Object.prototype.hasOwnProperty.call(c, key) ? c[key] : undefined;
}

/** Separates a key's meaning from its English (as gettext does). */
const I18N_CTX = "\u0004";

/** The English a key shows: itself, or for one with a meaning (NC_), its text. */
function i18nEnglish(key) { return key.slice(key.indexOf(I18N_CTX) + 1); }

function t(text, args) {
  const v = i18nLookup(text);
  return i18nFill(typeof v === "string" ? v : i18nEnglish(text), args);
}

/** The same English text meaning something else: told apart by `context`. */
function tc(context, text, args) { return t(context + I18N_CTX + text, args); }

/** `one` or `other` (English), or the catalogue's form for `n`. `n` is also {n}. */
function tn(n, one, other, args) {
  const all = { n, ...args };
  const v = i18nLookup(other);
  if (v && typeof v === "object") {
    const form = v[I18N.plural.select(n)] ?? v.other;
    if (typeof form === "string") return i18nFill(form, all);
  }
  return i18nFill(n === 1 ? one : other, all);
}

/**
 * Marks English text as a key without translating it yet: for tables of labels, shown
 * later with t(). (The checks find keys by these calls.)
 */
function N_(text) { return text; }

/** N_ for English that means something else elsewhere: a key for t(), as tc's. */
function NC_(context, text) { return context + I18N_CTX + text; }

/**
 * Put `text`'s translation into `node`, its few inline tags (b, code, kbd, i, em,
 * strong, br) kept as elements and anything else as text; each {name} in `args` is
 * filled in as text, never as markup.
 */
function rich(node, text, args) {
  const v = i18nLookup(text);
  richInto(node, typeof v === "string" ? v : text, args);
}

function richInto(n, v, args) {
  // The allowed tags are the separators split keeps (at odd places); between them, text,
  // whatever it looks like.
  const parts = v.split(/(<\/?(?:b|code|kbd|i|em|strong)>|<br>)/);
  const stack = [n];
  const top = () => stack[stack.length - 1];
  n.replaceChildren();
  parts.forEach((p, i) => {
    if (i % 2 === 0) { if (p) top().append(document.createTextNode(i18nFill(p, args))); return; }
    const [, close, tag] = /^<(\/?)([a-z]+)>$/.exec(p);
    if (tag === "br") top().append(document.createElement("br"));
    // A closing tag closes its own element only.
    else if (close) { if (stack.length > 1 && top().tagName.toLowerCase() === tag) stack.pop(); }
    else { const e = document.createElement(tag); top().append(e); stack.push(e); }
  });
}

/** `v` with `digits` decimals, as the language writes numbers (English: as toFixed does). */
function num(v, digits) {
  if (I18N.lang === "en") return v.toFixed(digits);
  const f = I18N.numbers[digits] ??= new Intl.NumberFormat(I18N.lang, { minimumFractionDigits: digits, maximumFractionDigits: digits, useGrouping: false });
  return f.format(v);
}

/** `v` as it is (English: as String does), in the language's digits: a value the user gave. */
function numAsIs(v) {
  if (I18N.lang === "en") return String(v);
  const f = I18N.numbers.asIs ??= new Intl.NumberFormat(I18N.lang, { maximumFractionDigits: 6, useGrouping: false });
  return f.format(v);
}

/** The locale for dates and times: the system's in English (as before), else the language. */
function dateLocale() { return I18N.lang === "en" ? [] : I18N.lang; }

// ---------------------------------------------------------------------------
// The page's own text
// ---------------------------------------------------------------------------

const I18N_ATTRS = ["title", "placeholder", "aria-label"];
const I18N_TAGS = new Set(["B", "CODE", "KBD", "I", "EM", "STRONG", "BR"]);

/** Text as it is keyed: runs of white space as one space, none at the ends. */
function normText(s) { return s.replace(/\s+/g, " ").trim(); }

/**
 * Translate the page's text under `root` into the chosen language (nothing to do in
 * English). Elements marked data-i18n="html" are translated whole, their few inline tags
 * (b, code, kbd, i, em, strong, br) kept; data-i18n="slots" are sentences with controls
 * in them, each control marked data-slot="name" and keyed as {name}, so a translation
 * can put them anywhere in the sentence.
 */
function translatePage(root) {
  if (I18N.lang === "en") return;
  const ctxOf = (n) => n?.closest("[data-i18n-ctx]")?.dataset.i18nCtx;
  const keyed = (ctx, text) => (ctx ? ctx + I18N_CTX + text : text);
  const walk = (n, ctx) => {
    if (n.nodeType === Node.TEXT_NODE) {
      const key = normText(n.textContent);
      if (key && /\p{L}/u.test(key)) {
        const v = i18nLookup(keyed(ctx, key));
        if (typeof v === "string") {
          // Keep the spaces around it: they separate it from what's beside it.
          const lead = /^\s/.test(n.textContent) ? " " : "", trail = /\s$/.test(n.textContent) ? " " : "";
          n.textContent = lead + v + trail;
        }
      }
      return;
    }
    if (n.nodeType !== Node.ELEMENT_NODE) return;
    if (n.getAttribute("translate") === "no" || n.tagName === "SCRIPT" || n.tagName === "STYLE") return;
    ctx = n.dataset.i18nCtx ?? ctx;
    for (const a of I18N_ATTRS) {
      if (n.hasAttribute(a)) {
        const v = i18nLookup(keyed(ctx, normText(n.getAttribute(a))));
        if (typeof v === "string") n.setAttribute(a, v);
      }
    }
    const mode = n.dataset.i18n;
    if (mode === "html") return translateHtml(n, ctx);
    if (mode === "slots") return translateSlots(n, ctx);
    for (const c of [...n.childNodes]) walk(c, ctx);
  };
  // (Inside a part of the page with a meaning: that one.)
  walk(root, ctxOf(root.parentElement));
}

/** An element's inline markup as its key: the allowed tags, bare; text as it reads. */
function htmlKey(n) {
  let s = "";
  for (const c of n.childNodes) {
    if (c.nodeType === Node.TEXT_NODE) s += c.textContent;
    else if (c.nodeType === Node.ELEMENT_NODE && I18N_TAGS.has(c.tagName)) {
      const tag = c.tagName.toLowerCase();
      s += tag === "br" ? "<br>" : `<${tag}>${htmlKey(c)}</${tag}>`;
    }
  }
  return s;
}

function translateHtml(n, ctx) {
  const key = normText(htmlKey(n));
  const v = i18nLookup(ctx ? ctx + I18N_CTX + key : key);
  // Only the allowed tags, without attributes; everything else is text.
  if (typeof v === "string") richInto(n, v);
}

/** A sentence with controls in it as its key: each control as {its data-slot}. */
function slotsKey(n) {
  let s = "";
  for (const c of n.childNodes) {
    if (c.nodeType === Node.TEXT_NODE) s += c.textContent;
    else if (c.nodeType === Node.ELEMENT_NODE) s += c.dataset.slot ? `{${c.dataset.slot}}` : c.textContent;
  }
  return s;
}

function translateSlots(n, ctx) {
  const slots = {};
  for (const c of n.children) if (c.dataset.slot) slots[c.dataset.slot] = c;
  // The controls' own text (an option's label) is translated as any other.
  for (const c of Object.values(slots)) translatePage(c);
  const key = normText(slotsKey(n));
  const v = i18nLookup(ctx ? ctx + I18N_CTX + key : key);
  if (typeof v !== "string") return;
  const parts = v.split(/\{([A-Za-z_][A-Za-z0-9_]*)\}/);
  const keep = [];
  parts.forEach((p, i) => {
    if (i % 2 === 0) { if (p) keep.push(document.createTextNode(p)); }
    else keep.push(slots[p] ?? document.createTextNode(`{${p}}`));
  });
  n.replaceChildren(...keep);
}

// ---------------------------------------------------------------------------
// Choosing and loading the language
// ---------------------------------------------------------------------------

/** Load ui/i18n/<code>.js (a script: the app's security policy allows no fetch). */
function loadCatalogue(code) {
  if (code === "en" || I18N.cat[code] || !/^[A-Za-z]{2,3}(-[A-Za-z0-9]{2,8})*$/.test(code)) return Promise.resolve();
  return new Promise((done) => {
    const s = document.createElement("script");
    s.src = `i18n/${code}.js`;
    s.onload = done;
    // Missing or broken: English, rather than no page.
    s.onerror = () => { console.error(`No catalogue for ${code}`); done(); };
    document.head.append(s);
  });
}

/** Show `code` from now on (its catalogue loaded first). */
async function useLanguage(code) {
  await loadCatalogue(code);
  I18N.lang = code === "en" || I18N.cat[code] ? code : "en";
  I18N.plural = new Intl.PluralRules(I18N.lang);
  I18N.numbers = {};
  document.documentElement.lang = I18N.lang;
}
