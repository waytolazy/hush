// Hush: this document's Referrer-Policy *header* was weak (unsafe-url / no-referrer-when-downgrade).
// A <meta name="referrer"> overrides the header, so add the floor. Skipped when the page has its own
// meta with a policy: that one already overrode the header, and referrer-floor.js fixes weak ones.
(() => {
  const put = () => {
    const at = document.head || document.documentElement;
    if (!at) return false;
    if (![...document.querySelectorAll('meta[name="referrer" i]')].some((m) => (m.content || "").trim())) {
      const m = document.createElement("meta");
      m.name = "referrer";
      m.content = "strict-origin-when-cross-origin";
      at.appendChild(m);
    }
    return true;
  };
  if (!put()) new MutationObserver((_, o) => { if (put()) o.disconnect(); }).observe(document, { childList: true, subtree: true });
})();
