// Injected into background tabs (all frames) only while "Read unread tabs" is
// loading unloaded tabs, so videos and audio cannot start playing while hidden.
(() => {
    if (window.__tabSearchQuiet)
        return;
    window.__tabSearchQuiet = true;

    const origPlay = HTMLMediaElement.prototype.play;
    const AudioCtx = window.AudioContext || window.webkitAudioContext;
    const origResume = AudioCtx?.prototype?.resume;
    const isHidden = () => document.visibilityState !== 'visible';

    HTMLMediaElement.prototype.play = function (...args) {
        if (isHidden()) {
            try { this.pause(); } catch {}
            return Promise.resolve();
        }
        return origPlay.apply(this, args);
    };

    if (origResume) {
        AudioCtx.prototype.resume = function (...args) {
            if (isHidden())
                return Promise.resolve();
            return origResume.apply(this, args);
        };
    }

    const silence = el => {
        if (!el || !isHidden())
            return;
        if (el.tagName === 'VIDEO' || el.tagName === 'AUDIO') {
            el.autoplay = false;
            try { el.removeAttribute('autoplay'); } catch {}
            try { el.pause(); } catch {}
        }
    };

    const stopAll = root => {
        if (!root || !isHidden())
            return;
        silence(root);
        if (root.querySelectorAll) {
            for (const el of root.querySelectorAll('video, audio'))
                silence(el);
        }
    };

    const onPlayCapture = e => {
        if (isHidden() && e.target && typeof e.target.pause === 'function') {
            try { e.target.pause(); } catch {}
        }
    };
    document.addEventListener('play', onPlayCapture, true);

    let obs = null;
    if (typeof MutationObserver === 'function') {
        obs = new MutationObserver(muts => {
            if (!isHidden())
                return;
            for (const m of muts) {
                for (const n of m.addedNodes) {
                    if (n.nodeType === 1)
                        stopAll(n);
                }
            }
        });
        const target = document.documentElement || document;
        if (target)
            obs.observe(target, { childList: true, subtree: true });
    }

    if (document.documentElement)
        stopAll(document.documentElement);

    const onVis = () => {
        if (!isHidden()) {
            HTMLMediaElement.prototype.play = origPlay;
            if (origResume)
                AudioCtx.prototype.resume = origResume;
            if (obs) {
                obs.disconnect();
                obs = null;
            }
            document.removeEventListener('play', onPlayCapture, true);
            document.removeEventListener('visibilitychange', onVis, true);
        }
    };
    document.addEventListener('visibilitychange', onVis, true);
})();
