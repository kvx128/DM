// Clicking a magnet link hands it to dm. If dm is off or can't be reached, the link
// goes on to the browser's own handling. Hold Alt (or Ctrl/Shift) to skip dm.
document.addEventListener(
  "click",
  (e) => {
    if (e.button !== 0 || e.altKey || e.ctrlKey || e.shiftKey || e.metaKey) return;
    const a = e.composedPath().find((n) => n instanceof HTMLAnchorElement && n.href);
    if (!a || !/^magnet:\?/i.test(a.href)) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    const href = a.href;
    const fallback = () => { window.location.href = href; };
    chrome.runtime.sendMessage({ type: "magnet", uri: href }).then((r) => { if (!r?.ok) fallback(); }, fallback);
  },
  true,
);
