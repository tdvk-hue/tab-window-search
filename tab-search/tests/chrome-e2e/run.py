# End-to-end test of the Chrome extension in a THROWAWAY headless Chrome
# profile (never your own), against a test daemon with a throwaway key.
# Test tooling only, not shipped. Needs a prior `sh tab-search/install.sh`
# (or `sh tab-search/extension/build.sh` + `cargo build -p tab-searchd -p tab-search-host`).
#   python3 -I tab-search/tests/chrome-e2e/run.py
# Pages are served locally; www.youtube.com is mapped to a local TLS server
# with a certificate generated per run. Chrome's network is restricted to
# those two mapped names (MAP * ~NOTFOUND).
import json, os, select, shutil, ssl, subprocess, sys, tempfile, threading, time
from http.server import ThreadingHTTPServer, SimpleHTTPRequestHandler
from functools import partial

HERE = os.path.dirname(os.path.abspath(__file__))
WS = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
EXT_ID = "hndhjkehfgbfoiilmfgingockdmjjfde"
root = tempfile.mkdtemp(prefix="ts-e2e-")
rundir = tempfile.mkdtemp(prefix="tse2e-", dir=os.environ.get("XDG_RUNTIME_DIR") or "/tmp")  # socket paths max 108 bytes
env = dict(os.environ, XDG_RUNTIME_DIR=rundir, XDG_STATE_HOME=f"{root}/state", XDG_CONFIG_HOME=f"{root}/config",
           TAB_SEARCH_TEST_KEY="00"*32, TAB_SEARCH_KEYRING="off")
for d in ("state", "config", "profile/NativeMessagingHosts"): os.makedirs(f"{root}/{d}", exist_ok=True)
ok = True
def check(cond, what):
    global ok
    print(("  PASS " if cond else "  FAIL ") + what); ok &= bool(cond)

daemon = subprocess.Popen([f"{WS}/target/debug/tab-searchd"], env=env, stderr=open(f"{root}/daemon.log", "w"))
time.sleep(0.5)

played_requests = []

class Q(SimpleHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        self.path = self.path.split("?")[0]
        if self.path == "/played":
            played_requests.append(time.time())
            self.send_response(204)
            self.end_headers()
            return
        if self.path == "/watch": self.path = "/watch.html"
        if self.path.startswith("/vi/"):  # stand-in for YouTube's image server
            self.path = "/cover.jpg"
        return super().do_GET()
http = ThreadingHTTPServer(("127.0.0.1", 0), partial(Q, directory=f"{HERE}/www"))
https = ThreadingHTTPServer(("127.0.0.1", 0), partial(Q, directory=f"{HERE}/yt"))
subprocess.run(["magick", "-size", "1280x720", "gradient:#c00-#300", f"{root}/cover.jpg"], check=True)
shutil.copy(f"{root}/cover.jpg", f"{HERE}/yt/cover.jpg")
subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", f"{root}/key.pem", "-out", f"{root}/cert.pem",
    "-days", "1", "-subj", "/CN=www.youtube.com", "-addext", "subjectAltName=DNS:www.youtube.com,DNS:i.ytimg.com"], check=True, capture_output=True)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); ctx.load_cert_chain(f"{root}/cert.pem", f"{root}/key.pem")
https.socket = ctx.wrap_socket(https.socket, server_side=True)
for s in (http, https): threading.Thread(target=s.serve_forever, daemon=True).start()

ext = f"{root}/ext"
shutil.copytree(f"{WS}/tab-search/extension/dist", ext)
m = json.load(open(f"{ext}/manifest.json"))
m["host_permissions"] = ["<all_urls>"]; m.pop("optional_host_permissions")  # test only: no click needed
json.dump(m, open(f"{ext}/manifest.json", "w"))
json.dump({"name": "local.tab_search", "description": "test", "path": f"{WS}/target/debug/tab-search-host",
           "type": "stdio", "allowed_origins": [f"chrome-extension://{EXT_ID}/"]},
          open(f"{root}/profile/NativeMessagingHosts/local.tab_search.json", "w"))

r1, w1 = os.pipe(); r2, w2 = os.pipe()
def fds():
    os.dup2(r1, 3); os.dup2(w2, 4)
chrome = subprocess.Popen(["google-chrome", "--headless=new", f"--user-data-dir={root}/profile", "--remote-debugging-pipe",
    "--enable-unsafe-extension-debugging", "--no-first-run", "--no-default-browser-check", "--disable-background-networking",
    "--disable-component-update", "--disable-sync", "--no-pings", "--ignore-certificate-errors", "--window-size=1280,800",
    f"--host-resolver-rules=MAP news.test.example:80 127.0.0.1:{http.server_port}, MAP www.youtube.com:443 127.0.0.1:{https.server_port}, MAP i.ytimg.com:443 127.0.0.1:{https.server_port}, MAP * ~NOTFOUND",
    "about:blank"], env=dict(env, TMPDIR=rundir), pass_fds=(3, 4), preexec_fn=fds, stderr=open(f"{root}/chrome.log", "w"))
os.close(r1); os.close(w2)
wpipe = os.fdopen(w1, "wb", buffering=0); rpipe = os.fdopen(r2, "rb", buffering=0)
buf = b""; mid = 0
def cdp(method, params=None, session=None, timeout=20):
    global buf, mid
    mid += 1; msg = {"id": mid, "method": method, "params": params or {}}
    if session: msg["sessionId"] = session
    wpipe.write(json.dumps(msg).encode() + b"\0")
    end = time.time() + timeout
    while time.time() < end:
        while b"\0" not in buf:
            if chrome.poll() is not None: raise RuntimeError(f"Chrome exited, see {root}/chrome.log")
            if select.select([r2], [], [], 1)[0]: buf += os.read(r2, 1 << 20)
            elif time.time() > end: raise TimeoutError(method)
        line, buf = buf.split(b"\0", 1)
        r = json.loads(line)
        if r.get("id") == mid:
            if "error" in r: raise RuntimeError(f"{method}: {r['error']}")
            return r.get("result", {})
    raise TimeoutError(method)

def cli(*args):
    return subprocess.run([f"{WS}/target/debug/tab-searchd", *args], env=env, capture_output=True, text=True).stdout
def found(q): return "nothing found" not in cli("search", q)

try:
    print("Extension")
    eid = cdp("Extensions.loadUnpacked", {"path": ext})["id"]
    check(eid == EXT_ID, f"loads with the pinned ID ({eid})")
    tabs = {}
    for name, url in [("login", "http://news.test.example/login.html"), ("yt", "https://www.youtube.com/watch?v=abc123def45"),
                      ("article", "http://news.test.example/article.html")]:
        tabs[name] = cdp("Target.createTarget", {"url": url})["targetId"]
        time.sleep(0.4)
    time.sleep(6)
    st = json.loads(cli("status"))
    print("Indexing"); print("   ", {k: st[k] for k in ("open_tabs", "indexed_pages", "thumbnails", "browser_connected")})
    check(st["browser_connected"], "extension connected to the daemon through the Rust host")
    check(found("zqxbodycanary"), "page text is searchable")
    check(found("fjord ålesund"), "title + description searchable (accent folding)")
    check(not found("hiddenwordcanary"), "hidden text is not read")
    check(not found("draftcanary"), "textarea (typed drafts) is not read")
    check(not found("editablecanary"), "contenteditable is not read")
    check(not found("4111"), "card number redacted")
    check(found("sign in") and not found("loginpagecanary"), "password page: title only, text not read")
    out = cli("search", "techtalk")
    check("TechTalk Lab" in out, "YouTube: found by channel name (techtalk)")
    check(found("commentcanary"), "YouTube: comments are read")
    check(not found("OtherCreatorRecommendation"), "YouTube: recommendations column is not read")
    check("41:07" in out, "YouTube: duration picked up")
    check(st["thumbnails"] >= 2, f"screenshot of the visible tab + YouTube cover for the unviewed tab ({st['thumbnails']})")
    check("[screenshot]" in cli("search", "techtalk"), "YouTube tab that was never viewed got its cover (nothing played)")

    print("App windows (AI apps) are ignored")
    sw = [t for t in cdp("Target.getTargets")["targetInfos"] if t["type"] == "service_worker" and EXT_ID in t["url"]]
    if sw:
        ssw = cdp("Target.attachToTarget", {"targetId": sw[0]["targetId"], "flatten": True})["sessionId"]
        cdp("Runtime.evaluate", {"expression": "chrome.windows.create({url:'http://news.test.example/apppage.html', type:'popup'})", "awaitPromise": True}, ssw)
        time.sleep(4)
        check(not found("appwindowcanary") and not found("chat app window"), "page in a popup/app window: not listed, not read")
    else:
        check(False, "found the extension's service worker")

    print("Popup")
    pid = cdp("Target.createTarget", {"url": f"chrome-extension://{EXT_ID}/popup.html"})["targetId"]
    sess = cdp("Target.attachToTarget", {"targetId": pid, "flatten": True})["sessionId"]
    time.sleep(1.5)
    cdp("Runtime.evaluate", {"expression": "const q=document.getElementById('q'); q.value='techt'; q.dispatchEvent(new Event('input'));"}, sess)
    time.sleep(1.0)
    txt = cdp("Runtime.evaluate", {"expression": "document.getElementById('results').innerText", "returnByValue": True}, sess)["result"]["value"]
    check("He reacts to the new patch" in txt and "TechTalk Lab" in txt, "popup search shows the YouTube tab while typing 'techt'")
    cdp("Emulation.setDeviceMetricsOverride", {"width": 600, "height": 330, "deviceScaleFactor": 2, "mobile": False}, sess)
    import base64
    png = cdp("Page.captureScreenshot", {"format": "png"}, sess)["data"]
    open(f"{root}/popup.png", "wb").write(base64.b64decode(png))
    errs = cdp("Runtime.evaluate", {"expression": "document.getElementById('note').innerText", "returnByValue": True}, sess)["result"]["value"]
    check(errs == "", f"popup shows no error ({errs!r})")

    print("Gather (Enter on a search moves all matches into one window)")
    import socket, struct
    def viewer(req):
        c = socket.socket(socket.AF_UNIX); c.connect(f"{rundir}/tab-search/sock")
        def send(m):
            d = json.dumps(m).encode(); c.sendall(struct.pack("=I", len(d)) + d)
            n = struct.unpack("=I", c.recv(4, socket.MSG_WAITALL))[0]
            return json.loads(c.recv(n, socket.MSG_WAITALL))
        send({"type": "hello", "version": 1, "role": "viewer"}); r = send(req); c.close(); return r
    def win_of_targets():
        return cdp("Runtime.evaluate", {"expression": "chrome.tabs.query({}).then(t=>JSON.stringify(t.map(x=>[x.url,x.windowId,x.pinned])))",
                                        "awaitPromise": True, "returnByValue": True}, ssw)["result"]["value"]
    cdp("Target.createTarget", {"url": "https://www.youtube.com/watch?v=zzzzzzzzzzz", "newWindow": True})
    cdp("Target.createTarget", {"url": "http://news.test.example/login.html?w2", "newWindow": True})
    time.sleep(4)
    hits = viewer({"type": "search", "query": "techtalk", "limit": 60})["hits"]
    check(any(abs((h.get("progress") or 0) - 0.4) < 0.05 for h in hits), f"YouTube: watch progress extracted ({[h.get('progress') for h in hits]})")
    check(any(h.get("views") == 1234567 and h.get("likes") == 48231 for h in hits),
          f"YouTube: views & likes extracted ({[(h.get('views'), h.get('likes')) for h in hits]})")
    check(len(hits) == 2 and len({h["window_id"] for h in hits}) == 2, f"two techtalk tabs in two windows ({len(hits)})")
    r = viewer({"type": "gather", "tab_ids": [h["tab_id"] for h in hits]})
    check(r.get("type") == "ok", f"gather accepted ({r})")
    time.sleep(2.5)
    tabs_now = json.loads(win_of_targets())
    yt_wins = {w for u, w, _ in tabs_now if "youtube.com" in u}
    check(len(yt_wins) == 1 and sum(1 for u, w, _ in tabs_now if w in yt_wins) == 2, f"both techtalk tabs now share one window, alone ({tabs_now})")
    app_win = [w for u, w, _ in tabs_now if "apppage" in u]
    check(app_win and app_win[0] not in yt_wins, "the popup/app window was not touched")
    check(found("commentcanary") and "[screenshot]" in cli("search", "techtalk"), "moved tabs keep their text and pictures")
    hits2 = viewer({"type": "search", "query": "techtalk", "limit": 60})["hits"]
    check({h["window_id"] for h in hits2} == yt_wins, "daemon knows the tabs' new window")

    print("Closing a tab (via browser and via CloseTab)")
    cdp("Target.closeTarget", {"targetId": tabs["article"]})
    time.sleep(1.5)
    check(not found("zqxbodycanary"), "closed tab's text is deleted")
    yt_hit = viewer({"type": "search", "query": "techtalk", "limit": 10})["hits"][0]
    r_close = viewer({"type": "close_tab", "tab_id": yt_hit["tab_id"]})
    check(r_close.get("type") == "ok", f"close_tab accepted ({r_close})")
    time.sleep(1.5)
    hits_after = viewer({"type": "search", "query": "techtalk", "limit": 10})["hits"]
    check(all(h["tab_id"] != yt_hit["tab_id"] for h in hits_after), "close_tab removed tab from Chrome and daemon")

    print("Silent read of unread discarded tabs (no media playback)")
    viewer({"type": "set_paused", "paused": True})
    autoplay_tab = json.loads(cdp("Runtime.evaluate", {
        "expression": "chrome.tabs.create({url:'http://news.test.example/autoplay.html', active:false}).then(t=>JSON.stringify(t.id))",
        "awaitPromise": True, "returnByValue": True,
    }, ssw)["result"]["value"])
    time.sleep(1.5)
    disc = json.loads(cdp("Runtime.evaluate", {
        "expression": f"chrome.tabs.discard({autoplay_tab}).then(t=>JSON.stringify({{id:t.id, discarded:t.discarded}}))",
        "awaitPromise": True, "returnByValue": True,
    }, ssw)["result"]["value"])
    check(disc.get("discarded") is True, f"discarded background tab for unread test ({disc})")
    disc_id = disc["id"]
    played_requests.clear()
    viewer({"type": "set_paused", "paused": False})
    time.sleep(1.5)
    st_un = viewer({"type": "status"})["status"]
    check(st_un["unread_tabs"] >= 1 and not found("unreadvideocanary"),
          f"discarded tab is reported as unread and unindexed ({st_un})")
    r_read = viewer({"type": "read_unread"})
    check(r_read.get("type") == "ok", f"read_unread accepted ({r_read})")
    deadline = time.time() + 12
    while time.time() < deadline:
        st_now = viewer({"type": "status"})["status"]
        if not st_now["scan_active"] and found("unreadvideocanary"):
            break
        time.sleep(0.3)
    tab_after = json.loads(cdp("Runtime.evaluate", {
        "expression": "chrome.tabs.query({url:'http://news.test.example/autoplay.html'}).then(ts=>{const t=ts[0]||{};return JSON.stringify({discarded:t.discarded, active:t.active, muted:Boolean(t.mutedInfo&&t.mutedInfo.muted)});})",
        "awaitPromise": True, "returnByValue": True,
    }, ssw)["result"]["value"])
    check(found("unreadvideocanary"), "unread tab text indexed by quiet scan")
    check(len(played_requests) == 0, f"media did not play during quiet scan ({played_requests})")
    check(tab_after.get("discarded") is True and tab_after.get("active") is False and tab_after.get("muted") is False,
          f"previously discarded tab restored to discarded/inactive/unmuted ({tab_after})")

    print("Policy controls (SetYoutubeCovers + AllowSite)")
    r_cov = viewer({"type": "set_youtube_covers", "enabled": False})
    check(r_cov.get("type") == "ok" and not viewer({"type": "status"})["status"]["youtube_covers"], "youtube_covers disabled")
    viewer({"type": "set_youtube_covers", "enabled": True})
    r_allow = viewer({"type": "allow_site", "host": "dnb.no"})
    pol = viewer({"type": "get_policy"})
    check(r_allow.get("type") == "ok" and "dnb.no" not in pol["deny"], "allow_site removes host from denylist")
    print("Disk")
    leak = subprocess.run(["grep", "-rlai", "zqxbodycanary\\|techtalk\\|commentcanary", f"{root}/state", f"{root}/config", rundir], capture_output=True, text=True).stdout
    check(leak == "", "no plaintext page data in the daemon's directories")
except Exception:
    import traceback
    traceback.print_exc()
    ok = False
finally:
    try: cdp("Browser.close", timeout=5)
    except Exception: pass
    chrome.wait(timeout=10)
    daemon.terminate(); daemon.wait()
    log = open(f"{root}/daemon.log").read()
    check("techtalk" not in log.lower() and "canary" not in log, "daemon log has no page data")
    print("RESULT:", "ALL PASS" if ok else "FAILURES")
    print("logs and popup screenshot:", root)
    shutil.rmtree(rundir, ignore_errors=True)
    sys.exit(0 if ok else 1)
