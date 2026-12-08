// Hush: never let a page loosen its referrer policy beyond strict-origin-when-cross-origin,
// so other sites get at most your origin, never the full URL. Runs in an isolated world;
// stricter policies (no-referrer, same-origin, ...) are left alone.
(() => {
  const OK = new Set(["no-referrer", "never", "same-origin", "origin", "strict-origin", "origin-when-cross-origin", "strict-origin-when-cross-origin"]);
  const FLOOR = "strict-origin-when-cross-origin";
  const weak = (v) => { v = (v || "").trim().toLowerCase(); return v !== "" && !OK.has(v); };
  const fix = (el) => {
    if (el.tagName === "META" && (el.getAttribute("name") || "").toLowerCase() === "referrer" && weak(el.getAttribute("content"))) {
      el.setAttribute("content", FLOOR);
    }
    if (el.hasAttribute("referrerpolicy") && weak(el.getAttribute("referrerpolicy"))) {
      el.setAttribute("referrerpolicy", FLOOR);
    }
  };
  const scan = (root) => {
    if (root.nodeType !== 1) return;
    fix(root);
    root.querySelectorAll("meta[name], [referrerpolicy]").forEach(fix);
  };
  new MutationObserver((muts) => {
    for (const m of muts) {
      if (m.type === "attributes") fix(m.target);
      else m.addedNodes.forEach(scan);
    }
  }).observe(document, { subtree: true, childList: true, attributes: true, attributeFilter: ["content", "referrerpolicy", "name"] });
  if (document.documentElement) scan(document.documentElement);
})();
