// tab-search: pauses playing media elements in a tab on demand ("Pause all videos").
(() => {
  const pauseIn = (root) => {
    for (const el of root.querySelectorAll('video, audio')) {
      try {
        if (!el.paused) el.pause();
      } catch {}
    }
    for (const host of root.querySelectorAll('*')) {
      if (host.shadowRoot) pauseIn(host.shadowRoot);
    }
  };
  try {
    pauseIn(document);
  } catch {}
})();
