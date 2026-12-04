# tab-search — architecture

Full-text search over everything open in Chrome (page text, YouTube channel
names, descriptions), private by construction, shown in its own dedicated
glass pop-up window (`tab-search-ui`, Super+Shift+A) built on `shared/shell-kit`.

Status: **phases 1–4 implemented.**
- Daemon: sandboxed user service; `tab-searchd doctor` checks all security invariants.
- Chrome side:
  - native-messaging host `tab-search-host` (Rust);
  - extension in Rust→WASM (content extractor + service worker + popup).
- Window (`tab-search-ui`): resident GTK 4 pop-up sharing look, glass, and live previews with the AI Launcher via `shared/shell-kit`.
- Settings: "Tab Search" page in the AI Launcher extension preferences (status, shortcut, 3-mode Gather, pause, YouTube cover toggle, denylist editor, wipe).

Language: **Rust everywhere** (user decision): daemon, protocol, host shim,
pop-up UI. The extension logic is also Rust, compiled to WebAssembly. JavaScript
exists only where Chrome and GNOME Shell require it.

Decisions (user, 2026-11-01):
1. Closed tabs: text and screenshots are **deleted the moment the tab closes**. No retention option.
2. Work sites: not used on this PC, so there is no work denylist.
3. Thumbnails: **screenshots of the page as it looks**, same idea as the AI Launcher's window previews.
   - *Revised by the user the same day ("find a way to pull them … without starting any videos"):* a YouTube tab that has no screenshot yet gets the video's cover image from `i.ytimg.com`.
   - The request carries the video ID only, with no cookies and no referrer. It is the extension's only network access (CSP `connect-src https://i.ytimg.com`).
   - A real screenshot always replaces the cover, and a cover never replaces a screenshot.
4. AI apps (ChatGPT, Grok, … installed as Chrome apps) are not tab search's business: Chrome app windows are ignored entirely. Only tabs in normal browser windows count.
5. Shortcut: Super+Shift+A.

---

## 1. Goals and non-goals

Goals
- Find a tab by any word visible on the page, not just title/URL
  ("techtalk" → that creator's video, even though the tab title is only the video name).
- Nothing leaves the laptop. Not "we promise" — the components that touch page
  text are *technically unable* to open a network connection.
- Nothing readable on disk. Even on an unencrypted disk (`/home` without LUKS),
  the index is only ever written encrypted.
- Fast enough to feel instant from your global shortcut; zero cost when idle.
- Small, auditable, no third-party JavaScript, minimal Rust dependencies.

Non-goals (v1)
- Protecting against malware already running as your user. A process with your
  UID can already read Chrome's history, keylog you, or ptrace Chrome. We make
  that harder where it's cheap (see §6), but don't claim to stop it.
- Other browsers, sync between machines, cloud anything.
- Indexing browsing history or closed tabs: only currently open tabs exist in the index.

## 2. Components

```
 Chrome (your profile)                                    your session
 ┌──────────────────────────────────────────┐
 │ content script (isolated world, top frame)│
 │   extracts visible text, sanitized        │
 │            │ runtime message (sender-checked)
 │            ▼                              │
 │ service worker  ── policy check #2 ──┐    │
 │   CSP: connect-src 'none'            │    │
 │   no remote code, no npm deps        │    │
 └──────────────────────────────────────┼────┘
                 native messaging (stdio, Chrome spawns it,
                 only our pinned extension ID allowed)
                                        ▼
                 ┌───────────────────────────────┐
                 │ tab-search-host  (tiny shim)  │  Landlock: no fs, no net
                 │ validates frames, relays      │
                 └──────────────┬────────────────┘
                                │ Unix socket $XDG_RUNTIME_DIR/tab-search/sock
                                │ (dir 0700, SO_PEERCRED uid check)
                                ▼
                 ┌───────────────────────────────┐
                 │ tab-searchd  (systemd --user) │  PrivateNetwork, AF_UNIX only,
                 │ policy check #3, redaction    │  fs: own data dir only,
                 │ in-RAM BM25 index (own code)  │  not dumpable, no core files
                 │ encrypted snapshot on disk    │
                 └──────────────┬────────────────┘
                                │ same socket, query-only API
                                ▼
                 ┌───────────────────────────────┐
                 │ ai-launcher (existing, GTK4)  │  renders results as plain text,
                 │ "Tabs" view, later visual grid│  never markup
                 └───────────────────────────────┘
```

Why this split: the process that parses untrusted web text (the daemon) has no
network and no access outside its own directory. The launcher, which has a
display and runs your apps, never parses raw page text — it only receives
already-validated, length-capped search results.

## 3. Chrome extension (`extension/`)

Written by us in **Rust compiled to WebAssembly** (all logic: what to read,
skip rules, YouTube extras, throttling, message validation). It's wrapped in the
minimum JavaScript Chrome requires to load the module and call its APIs. No
npm, no third-party JS.
Loaded unpacked, so it **cannot be auto-updated, sold, or hijacked** through the
Web Store (the most common way trusted extensions turn malicious).

Manifest permissions (and nothing else):
| permission | why |
|---|---|
| `tabs` | titles/URLs of open tabs, activate a tab |
| `scripting` | register the content script dynamically (so denylisted sites never even get it injected) |
| `nativeMessaging` | talk to `tab-search-host` |
| `storage` | cache of policy only — never page text |
| `favicon` | favicons from Chrome's local cache (no network fetch) |
| `optional_host_permissions: <all_urls>` | you grant it explicitly; can be revoked in one click |

Explicitly **not** requested: history, cookies, webRequest, downloads,
debugger, identity, activeTab-on-everything, clipboard.

Hardening
- `"incognito": "not_allowed"` — incognito is never seen.
- CSP for extension pages and service worker:
  `script-src 'self' 'wasm-unsafe-eval'; connect-src https://i.ytimg.com; object-src 'none'; require-trusted-types-for 'script'; trusted-types 'none'`.
  - The extension can fetch nothing except YouTube cover images (decision 3), and it cannot inject HTML from strings.
- Screenshots are default-deny. Right before each capture, the service worker asks the page's content script whether a password, card or one-time-code field is showing.
  - No answer, or a different URL, means no screenshot.
  - "Yes" means no screenshot, and the daemon drops that page's stored text and screenshot (`Sensitive`).
- Extension ID pinned via `key` in the manifest; the native host manifest's
  `allowed_origins` lists only that ID. No other extension or website can
  connect to the host.
- Content script: top frame only (`allFrames: false`, ignores ad/iframe
  content), isolated world, `runAt: document_idle`.
- Service worker accepts messages only where `sender.id === chrome.runtime.id`,
  `sender.frameId === 0`, and `sender.url` matches the tab's current URL.
- Popup UI uses `textContent` only — never `innerHTML`.
- CSP adds `'wasm-unsafe-eval'` to `script-src` (required to instantiate our
  own bundled .wasm). No remote code can be loaded.
- The native-messaging host shim (`tab-search-host`) is Rust too.

What the content script reads
- Visible text via a TreeWalker that **skips** `input`, `textarea`, `select`,
  `[contenteditable]` (drafts you're typing), `script`, `style`, `noscript`,
  `[aria-hidden=true]`, hidden elements.
- **Skips the whole page** if it shows a password field, a credit-card
  autocomplete field (`cc-*`), or a one-time-code field.
- Site extras: YouTube channel name, description, duration, chapter titles
  (and handles YouTube's in-page navigation via `yt-navigate-finish`).
- Caps: 200 KB text per page, re-extract at most every 10 s per tab, debounced
  1.5 s after DOM changes, extraction chunked in `requestIdleCallback` so the
  page never stutters.

## 4. Privacy policy engine (enforced three times)

One source of truth: `~/.config/tab-search/policy.toml`, owned by the daemon.
The extension fetches it on connect.

1. **Injection** — denylisted sites are passed as `excludeMatches`, so the
   content script is never even injected there.
2. **Service worker** — re-checks the URL before forwarding.
3. **Daemon** — re-checks again and drops anything that slipped through
   (e.g. policy changed mid-flight).

Default denylist:
- Banking/payment: dnb.no, nordea, sparebank1, handelsbanken, vipps, bankid, paypal
- Government/health: altinn, nav.no, skatteetaten, helsenorge, *.gov
- Mail/chat: mail.google.com, outlook.*, web.whatsapp.com, messenger, discord
- Password managers & accounts: bitwarden, 1password, accounts.google.com
- Local: localhost, 127.0.0.1, file://, chrome://, chrome-extension://

Popup has "Don't index this site" (adds to denylist **and deletes what's
already indexed** for it) and "Pause indexing" (global kill switch).

URL scrubbing before storage: drop `user:pass@`, drop query params named like
`token, code, state, session, sid, auth, key, sig, signature, password,
access_token, id_token, otp, ticket`.

Text redaction in the daemon (before indexing): card numbers (Luhn-valid),
Norwegian fødselsnummer (checksum-valid), IBAN, long hex/base64 secrets (≥32
chars). Replaced with `[redacted]`.

## 5. Storage and encryption at rest

- The search index lives **only in RAM** (rebuilt at start in about 3 s for
  2,000 pages). Swap is zram (compressed RAM), so it never pages to disk.
- Persistence = one encrypted snapshot of the records:
  `~/.local/state/tab-search/store.bin` (systemd `StateDirectory`) — XChaCha20-Poly1305 (RustCrypto,
  NCC-audited), atomic write-and-rename, written at most every 60 s when dirty
  and on clean shutdown.
- Key: 256-bit random, stored in GNOME Keyring (Secret Service via `oo7`),
  unlocked by your login.
  - **Fingerprint login caveat:** fingerprint doesn't unlock the keyring. Until
    it's unlocked the daemon runs RAM-only, then merges the snapshot once the
    key is available. Nothing plaintext is written in the meantime.
- Directory `0700`, files `0600`, `CACHEDIR.TAG` so backup tools skip it.
- Retention: a tab's text and screenshot are **deleted when the tab closes**
  (purged from RAM immediately; the next snapshot no longer contains them).
  The snapshot only exists so that tabs that are still open survive a Chrome
  restart or reboot, and sleeping/discarded tabs (Memory Saver) stay
  searchable. On reconnect the extension sends the current tab list, and any
  record not matching an open tab is deleted.
- `tab-search wipe` — deletes snapshot + key, clears RAM index.

## 5b. Data lifecycle: where tab data lives and when it is deleted (as built)

The rule: **data exists only while its tab is open.** tab-searchd holds the one
registry of page text and screenshots; everything else is transient.

| where | what | deleted when |
|---|---|---|
| tab-searchd RAM (index + records) | text, title, channel, screenshot per open page | **immediately** when the tab closes, navigates elsewhere or its site is forgotten. Text and screenshot bytes are overwritten with zeros, not just freed. |
| `~/.local/state/tab-search/store.bin` (XChaCha20-Poly1305) | the same, for open tabs only, so they survive a reboot / Chrome restart | rewritten **~2 s after a deletion** (several closes → one write); other changes are saved at most every 3 min (SSD and battery) |
| tab window (`tab-search-ui`) RAM | decoded screenshots for the cards | closed tabs are dropped on the next open. Everything is dropped 2 min after the window is hidden. |
| extension service worker | per-tab timestamps and flags, no content | when the tab closes |
| content script (in the page) | a hash of the last text sent | with the page |
| Chrome connector (`tab-search-host`) | nothing, it only relays | n/a |
| logs (journal) | counts and error codes only, never URLs or text | n/a |

**Closing vs. quitting:**
- **Closing a tab** deletes its data at once.
- **Closing a window:** its tabs are hidden at once and deleted 8 s later, if Chrome is still running then. That holds even if it was the last browser window and an AI app window keeps Chrome alive.
- **Quitting Chrome:** the native connection drops within those 8 s, and the tabs are kept for Chrome's session restore. Restored tabs keep their text and screenshots, matched by URL. The first sync after Chrome starts deletes everything that didn't come back.
- **If the extension or daemon was off while you closed tabs,** that same sync catches up.

**Screenshots:**
- They're kept as long as the tab is open (encrypted on disk, so they survive restarts), and are deleted with the tab. Nothing is kept after close.
- If a tab is reopened (Ctrl+Shift+T), it gets a new screenshot the next time you view it.

**Honest limits:**
- `/home` is btrfs (copy-on-write) without disk encryption. Rewritten files leave old blocks on disk until they're reused. Those old blocks are **encrypted** snapshots, unreadable without the key in GNOME Keyring, which is itself protected by the login password.
- Full-disk encryption (LUKS) would close that gap entirely, and is the recommended next step for the whole machine.
- `tab-searchd wipe` deletes the key, which makes every old snapshot block permanently unreadable (crypto-shredding).

## 6. Daemon sandbox and process hardening

systemd user unit:
```
PrivateNetwork=yes            # no network namespace at all
RestrictAddressFamilies=AF_UNIX
ProtectSystem=strict
ProtectHome=tmpfs             # only BindPaths below are visible
StateDirectory= ConfigurationDirectory= RuntimeDirectory=tab-search (0700)
BindReadOnlyPaths=%h/.local/bin/tab-searchd
BindPaths=%t/bus               # session bus, only for the keyring
NoNewPrivileges=yes
MemoryDenyWriteExecute=yes
LockPersonality=yes
RestrictNamespaces=yes
SystemCallFilter=@system-service
SystemCallArchitectures=native
LimitCORE=0
```
Session bus, filtered (added after the 2026-11-01 review):
- The daemon doesn't get the real session bus. `tab-searchd-bus.service` runs `xdg-dbus-proxy --filter --talk=org.freedesktop.secrets`, the same tool Flatpak uses, and its socket is mounted where the bus would be.
- So the daemon can reach the keyring and nothing else. Without this, a compromised daemon could ask systemd to start a program outside the sandbox.
- `/run/dbus` (system bus) and `/run/systemd` are inaccessible to it.
- `MemoryMax=512M`.
- `tab-searchd doctor` checks "session D-Bus: filtered: keyring only" from inside the daemon.

Plus in-process, defense-in-depth (works even if started outside systemd):
- **Own network namespace:** if the daemon sees any network interface besides
  loopback at start, it unshares into a new user+network namespace (no
  interfaces at all). It then verifies that a TCP connect to an unroutable
  documentation address is refused at once. If that fails it **refuses to
  run**. The probe never reaches anyone, even on a normal network.
- **Landlock** (kernel has it): filesystem restricted to the dirs above; TCP
  bind/connect denied.
- `prctl(PR_SET_DUMPABLE, 0)`: no core dumps, and other same-user processes
  can't ptrace it or read `/proc/<pid>/mem` (yama ptrace_scope is 0 here, so
  this matters).
- Socket server checks `SO_PEERCRED` uid == your uid.

Native host shim (`tab-search-host`): ~150 lines, Landlock with no fs and no
network rights after connecting to the socket. Validates every frame (length
cap 1 MB, strict JSON schema, `deny_unknown_fields`) before relaying.

Logging: counts and error codes only — **never URLs, titles or text** (journald
persists logs). A `--debug` flag exists but must be passed by hand.

## 7. IPC protocol

Length-prefixed JSON over the Unix socket, versioned, strict schemas.

| from → to | messages |
|---|---|
| extension → daemon | `hello{version}`, `tabs_snapshot[...]`, `tab_updated`, `tab_closed`, `page_text{tab, url, title, text, extras}`, `favicon{png}` |
| daemon → extension | `policy{...}`, `activate_tab{tab_id}` (only an existing tab id — **no "open URL" command exists**, so nothing local can make Chrome navigate somewhere) |
| launcher → daemon | `search{query, limit}`, `list{group_by}`, `thumbnail{id}`, `activate{id}` |

Query results: title/channel/snippet capped in length, control characters and
bidi-override characters (U+202E etc.) stripped, so a malicious page can't
spoof what you see in the launcher.

## 8. Search

Own in-memory BM25F index (`daemon/src/index.rs`, ~300 lines) instead of tantivy: smaller dependency tree, auditable, plenty for thousands of pages. Words are stored once and postings are 12 bytes. Fields boosted: title > channel/author > site >
headings > body. Typo tolerance (fuzzy distance 1 for words ≥5 letters),
prefix matching while typing, Norwegian + English stemming, accent folding
("o" finds "ø" variants). Snippets with the matched words highlighted (as
spans in the UI, not markup strings).

## 9. Tab Search pop-up (`tab-search-ui`, Super+Shift+A)

Separate window (`local.tab.search`), built on `shared/shell-kit` (AI apps stay
separate in `ai-launcher`, user decision 2026-11-01):
- type to search instantly across titles, channels, headings, descriptions, and page text;
- **YouTube cards in true 16:9** (`224×126`, `448×252` at 2×) with title, channel,
  duration, and watch progress bar; other sites as `224×140` (`448×280` at 2×) cards with snippet;
- quick filter pills (`All`, `YouTube`, `Playing`), audible badge, and direct close (`×`, middle-click, `Delete` / `Ctrl+W`) via `CloseTab`;
- HiDPI: thumbnails stored at 2× card size, rendered as `GdkTexture` at the
  monitor's scale factor;
- Click (or Enter on a single card) → daemon → extension activates that exact tab and window.
- **Gather (2+ search matches):** configurable in Settings → Tab Search (`tabs-enter-action`):
  - `open` (default): Enter opens the top match; `Ctrl+Enter` or the "Gather N tabs" button moves all matches into one new window;
  - `gather`: Enter moves all matches into one new window (`Gather{tab_ids}`, display order, pinned stay pinned, maximized if the source was, best match active);
  - `ask`: Enter shows an inline confirmation bar before gathering.
  Normal windows only: app windows (AI apps) never move. Enter waits for the typed query's results.

Live previews (like GNOME's window previews): a card whose tab is the one
Chrome is showing in its window is drawn live by GNOME Shell (AI Launcher
extension `SetLive`, a Clutter clone of that Chrome window cropped below the
toolbar, rounded and clipped to the scrolled area), so a playing video moves.
`tab-search-ui` never receives those pixels and nothing is stored. Other tabs
(Chrome doesn't draw them) show their screenshot. Implemented via `shell-kit` `shell::Live`.

Thumbnails are screenshots of the page as it looks, captured with `chrome.tabs.captureVisibleTab`
when a tab has been visible and settled for ~1 s, and again after big changes
(SPA navigation), at most every 10 s per tab. Each one is stored at 2× card size
as JPEG and encrypted like the text. Chrome can only capture the tab in front, so a
background tab shows its screenshot from the last time you looked at it, and a
tab never viewed since install shows a placeholder (or YouTube cover if enabled) until you do. Images are decoded through GTK's
glycin loaders, which run sandboxed on Fedora. The screenshot is deleted with the
tab. Denylisted sites and pages with password or card fields are never
captured.

## 10. Performance budgets (measured 2026-11-01, release build)

Measured on 2,000 pages × 20 KB: `cargo test --release -p tab-searchd -- --ignored --nocapture bench`

| metric | target | measured |
|---|---|---|
| content-script main-thread time per extraction | ≤ 8 ms (chunked) | phase 2 |
| search latency, 2,000 pages | p95 < 15 ms | 0.06–4.1 ms (typo search slowest) |
| daemon memory, 2,000 pages | < 100 MB RSS | 94 MB (40 MB of it is page text) |
| idle CPU / wakeups | 0 (no polling, no timers when idle) | 0: the writer sleeps on a condvar |
| snapshot writes | ≤ 1 per 60 s, only when changed | yes; **deletions are saved at once** |
| indexing a page | | 1.4 ms (redaction 0.09 ms, done outside the lock) |
| daemon cold start incl. index rebuild | < 3 s | phase 2 measurement |

## 11. Supply chain

- Rust: few crates: serde/serde_json, regex (shared with the launcher),
  unicode-normalization, chacha20poly1305 + getrandom + zeroize (RustCrypto),
  zbus (keyring, blocking API), landlock, libc.
- `Cargo.lock` is committed, and builds use `--locked`.
- No networking crate in the daemon's dependency tree.
- **Not yet done:** `cargo deny` / `cargo audit` aren't installed, so `install.sh` doesn't run them yet. To do: `cargo install cargo-deny cargo-audit`, then add them to install.sh (with bans on reqwest/hyper/ureq).
- JavaScript: zero dependencies.

## 12. How it gets verified (not just claimed)

- **Canary test:** open a page containing a unique random string, let it index,
  then search the whole disk for that string — must find nothing plaintext.
- **No-network test:** inside the sandbox, the daemon tries to open a TCP and a
  UDP socket at startup in test mode and asserts it fails.
- `strace -f -e trace=network` on daemon and host during a session: only AF_UNIX.
- Fuzzing the frame decoder and policy matcher (`cargo fuzz`).
- Policy tests: password page, card form, denylisted site, incognito → nothing
  indexed. "Don't index this site" removes existing entries.
- Spoofing tests: page text with bidi overrides / huge strings / fake markup
  renders harmlessly in the launcher.
- File modes, `PR_SET_DUMPABLE`, `LimitCORE` checked by a `tab-search doctor`
  command.

## 13. Working in tandem with the AI Launcher

The two are separate pop-up windows with separate shortcuts (AI apps stay in
`ai-launcher`, Chrome tabs stay in `tab-search-ui`), sharing one look and core:

- **One Cargo workspace** (`Cargo.toml`): one lockfile, one
  release profile, one `cargo test`. Both apps build from it.
- **One shared UI kit** (`shared/shell-kit`): resident-app pattern, glass
  (`SetGlass`), live previews (`SetLive`), window raising (`List`/`Activate`),
  shared CSS (`style::BASE_CSS`), card geometry (`CARD_W`×`CARD_H` / `YT_CARD_H`),
  and live appearance settings.
- **One protocol crate** (`tab-search/proto`): the daemon serves it, the host
  shim relays it, and `tab-search-ui` links its `Client`. It also holds
  `display::clean` (bidi/control stripping) and `policy` (site rules).
- **One screenshot rule:** never plaintext on disk. The launcher keeps window
  captures in `$XDG_RUNTIME_DIR` (RAM). tab-search keeps tab screenshots in RAM
  and in the encrypted snapshot.
- **Opening a tab:** `tab-search-ui` asks the daemon → the daemon tells Chrome
  which tab → `tab-search-ui` raises the Chrome window through the GNOME
  extension's `Activate` (Wayland doesn't let Chrome raise itself).
- **Shared code:** `tab-search-harden` (sandbox) is used by the daemon and
  the host, and `tab_search_proto::policy` (site rules) by the daemon and the
  extension (WASM).
- **Settings:** a "Tab Search" page in the AI Launcher's settings window
  (status, shortcut, 3-mode Gather, pause, YouTube cover toggle, denylist editor, wipe), talking to the daemon socket.
- **Resident and instant:** both stay loaded.

## 14. Phases

1. ✅ Daemon: store, encryption, keyring, sandbox, policy, search, tests.
2. ✅ Extension (Rust→WASM) + native host (Rust); install script; Chrome popup search (Alt+Shift+F).
3. ✅ Dedicated `tab-search-ui` window (`local.tab.search`, Super+Shift+A) on `shared/shell-kit` with screenshots, live previews, and Chrome window raising.
4. ✅ Visual & settings polish: 16:9 YouTube cards with watch progress, audible badge, quick filters, direct tab close, 3-mode Gather, and the Tab Search settings page.

## 15. Existing privacy exposure (outside this project)

Measured 2026-11-01: 11 installed extensions already have read access to
every site, among them Video Downloader Professional, I don't care about
cookies, AdBlock, YouTube Summary with ChatGPT & Claude, Auto Quality for
YouTube, Video Speed Controller, Send to Kindle, Just Read, EPUBReader, Dark
Reader, Claude. Any one of them (or whoever buys it later) can read
what this tool indexes. Worth reviewing which are actually needed, or
switching rarely-used ones to "On click" site access in chrome://extensions.
Tab Manager Plus itself is clean (no network code, no site access).
