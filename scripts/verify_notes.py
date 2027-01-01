#!/usr/bin/env python3
"""Verify notes polish (night slice 17).

Daemon-only (single-domain) + plain headless Chromium driving the
notes app UI: create note, tags + tag cloud filter, folder create
+ move + filter, paste image (files API) + preview embed +
attachment delete cleanup, Markdown table/task-list/code
highlight, task toggle writes back, FTS search, export .md,
trash soft-delete/restore/purge with file cleanup.
Screenshots: docs/screenshots/53-notes-polish.png,
54-notes-trash.png. Run after `cargo build -p jm-daemon`.
"""
import base64
import glob
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = 18791
CDP_PORT = 19226
ORIGIN = f"http://127.0.0.1:{PORT}"
DATA_DIR = tempfile.mkdtemp(prefix="jm-notes-data-")


def check(cond, desc):
    if not cond:
        raise AssertionError(f"FAIL: {desc}")
    print(f"ok: {desc}")


def http(method, path, headers=None):
    req = urllib.request.Request(ORIGIN + path, method=method, headers=headers or {})
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


class Cdp:
    def __init__(self, ws_url):
        self.sock = ws_connect(ws_url)
        self.next_id = 0

    def call(self, method, **params):
        self.next_id += 1
        mid = self.next_id
        ws_send(self.sock, json.dumps({"id": mid, "method": method, "params": params}))
        while True:
            msg = json.loads(ws_recv(self.sock))
            if msg.get("id") == mid:
                if "error" in msg:
                    raise RuntimeError(f"{method}: {msg['error']}")
                return msg.get("result", {})

    def eval(self, expr):
        result = self.call("Runtime.evaluate", expression=expr,
                           returnByValue=True, awaitPromise=True)
        if "exceptionDetails" in result:
            raise RuntimeError(f"eval failed: {expr[:120]} -> {result['exceptionDetails']}")
        return result.get("result", {}).get("value")

    def wait_for(self, expr, desc, timeout=20):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            try:
                if self.eval(f"!!({expr})"):
                    print(f"ok: {desc}")
                    return
            except Exception as e:
                # Navigation destroys the JS context / document.body
                # is briefly null mid-redirect: not-yet, not failure.
                # The condition must still hold before the timeout.
                last = e
            time.sleep(0.3)
        raise AssertionError(
            f"FAIL: timeout waiting for {desc} ({expr}; last eval error: {last})")

    def screenshot(self, path):
        shot = self.call("Page.captureScreenshot", format="png")
        with open(path, "wb") as f:
            f.write(base64.b64decode(shot["data"]))
        print(f"ok: screenshot {path}")


def find_chromium():
    for pattern in (
        "~/.cache/ms-playwright/chromium-*/chrome-linux64/chrome",
        "~/.cache/ms-playwright/chromium_headless_shell-*/chrome-headless-shell-linux64/chrome-headless-shell",
    ):
        hits = sorted(glob.glob(os.path.expanduser(pattern)))
        if hits:
            return hits[-1]
    for name in ("chromium", "chromium-browser", "google-chrome"):
        path = shutil.which(name)
        if path:
            return path
    raise RuntimeError("no chromium found")


def main():
    daemon = subprocess.Popen(
        [os.path.join(ROOT, "target/debug/jm-daemon"),
         "--addr", f"127.0.0.1:{PORT}", "--data-dir", DATA_DIR,
         "--apps-dir", os.path.join(ROOT, "apps"), "--single-domain",
         "--public-url", ORIGIN],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    chrome = None
    try:
        for _ in range(50):
            try:
                if http("GET", "/health")[0] == 200:
                    break
            except Exception:
                pass
            time.sleep(0.2)
        else:
            raise RuntimeError("daemon did not come up")

        chrome = subprocess.Popen(
            [find_chromium(), "--headless=new", "--no-sandbox",
             f"--remote-debugging-port={CDP_PORT}", "--window-size=1400,950",
             f"--user-data-dir={tempfile.mkdtemp(prefix='jm-chrome-')}", "about:blank"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        targets = None
        for _ in range(50):
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{CDP_PORT}/json/list", timeout=3) as r:
                    targets = json.load(r)
                break
            except Exception:
                time.sleep(0.3)
        page = next(t for t in targets if t["type"] == "page")
        cdp = Cdp(page["webSocketDebuggerUrl"])
        cdp.call("Page.enable")
        cdp.call("Page.navigate", url=f"{ORIGIN}/apps/notes/")
        cdp.wait_for("window.__JM_APP__ && window.__JM_APP__.token", "notes got capability token")
        check("files" in cdp.eval("window.__JM_APP__.permissions.join(',')"),
              "manifest grants files permission")
        cdp.eval("""
          window.__prompts = [];
          window.prompt = () => window.__prompts.shift();
          window.confirm = () => true;
          window.__set = (id, v) => { const e = document.getElementById(id);
            e.value = v; e.dispatchEvent(new Event('input', {bubbles: true})); };
          window.__enter = (id) => document.getElementById(id)
            .dispatchEvent(new KeyboardEvent('keydown', {key: 'Enter', bubbles: true}));
          true""")

        # --- create note 1 with rich markdown -------------------------
        cdp.eval("document.getElementById('new-note').click(); true")
        cdp.wait_for("document.getElementById('editor').style.display === 'flex'", "editor opens")
        body = ("紫色河马在跳舞，这是全文搜索的标记。\n\n"
                "| 名称 | 数量 |\n| --- | --- |\n| 苹果 | 3 |\n\n"
                "- [ ] 待办事项甲\n- [x] 已完成乙\n\n"
                "```js\nconst answer = 42; // 注释\n```\n")
        cdp.eval(f"window.__set('title', '第一篇笔记'); window.__set('body', {json.dumps(body)}); true")
        cdp.wait_for("document.getElementById('save-state').textContent.includes('已保存')",
                     "autosave note 1")

        # --- tags ------------------------------------------------------
        for tag in ("工作", "重要"):
            cdp.eval(f"window.__set('tag-input', {json.dumps(tag)}); window.__enter('tag-input'); true")
            cdp.wait_for(f"document.getElementById('tag-chips').textContent.includes('#{tag}')",
                         f"tag chip {tag}")
        check(cdp.eval("document.querySelectorAll('#tag-cloud .tag-chip').length") == 2,
              "tag cloud has 2 tags")

        # --- folder create + move --------------------------------------
        cdp.eval("window.__prompts = ['项目A']; document.getElementById('new-folder').click(); true")
        cdp.wait_for("document.getElementById('folder-list').textContent.includes('项目A')",
                     "folder created")
        cdp.eval("""(() => { const s = document.getElementById('folder-select');
          s.value = s.options[1].value;
          s.dispatchEvent(new Event('change', {bubbles: true})); return s.value; })()""")
        cdp.wait_for("document.querySelector('#folder-list .cnt').textContent === '1'",
                     "note moved into folder (count 1)")

        # --- paste image -----------------------------------------------
        cdp.eval("""(async () => {
          const c = document.createElement('canvas'); c.width = 8; c.height = 8;
          const x = c.getContext('2d'); x.fillStyle = '#f9ab00'; x.fillRect(0, 0, 8, 8);
          const blob = await new Promise(r => c.toBlob(r, 'image/png'));
          const file = new File([blob], 'paste.png', {type: 'image/png'});
          const dt = new DataTransfer(); dt.items.add(file);
          document.getElementById('body').dispatchEvent(
            new ClipboardEvent('paste', {clipboardData: dt, bubbles: true, cancelable: true}));
          return true; })()""")
        cdp.wait_for("document.getElementById('body').value.includes('jm-file:')",
                     "paste uploads and inserts jm-file ref")
        cdp.wait_for("document.getElementById('file-chips').textContent.includes('paste.png')",
                     "attachment chip shown")
        file_id = cdp.eval(
            "document.getElementById('body').value.match(/jm-file:([^)\\s]+)/)[1]")
        check(bool(file_id), f"attachment file id {file_id}")

        # --- preview: table / task / highlight / image ------------------
        cdp.eval("document.getElementById('mode-preview').click(); true")
        cdp.wait_for("document.querySelector('#preview table th') !== null", "table rendered")
        check(cdp.eval("document.querySelector('#preview table').textContent.includes('苹果')"),
              "table cell content")
        check(cdp.eval("document.querySelectorAll('#preview [data-task-line]').length") == 2,
              "task list rendered")
        check(cdp.eval("document.querySelector('#preview .tok-kw') !== null"),
              "code keyword highlighted")
        cdp.wait_for("(() => { const i = document.querySelector('#preview img');"
                     " return i && i.complete && i.naturalWidth > 0; })()",
                     "preview image loaded from files API")
        cdp.screenshot(os.path.join(ROOT, "docs/screenshots/53-notes-polish.png"))
        # toggle first task -> source rewritten
        cdp.eval("document.querySelector('#preview [data-task-line]').click(); true")
        cdp.wait_for("document.getElementById('body').value.includes('- [x] 待办事项甲')",
                     "task toggle writes back to source")
        cdp.eval("document.getElementById('mode-edit').click(); true")

        # --- export ------------------------------------------------------
        exported = cdp.eval("""(async () => {
          window.__export = null;
          const origCreate = URL.createObjectURL;
          URL.createObjectURL = (blob) => { window.__blob = blob; return 'blob:captured'; };
          const origClick = HTMLAnchorElement.prototype.click;
          HTMLAnchorElement.prototype.click = function () { window.__export = this.download; };
          document.getElementById('export-btn').click();
          HTMLAnchorElement.prototype.click = origClick;
          URL.createObjectURL = origCreate;
          return {name: window.__export, text: await window.__blob.text()};
        })()""")
        check(exported["name"] == "第一篇笔记.md", f"export filename {exported['name']}")
        check("tags: [工作, 重要]" in exported["text"] and "folder: 项目A" in exported["text"],
              "export frontmatter has tags+folder")
        check("jm-file:" not in exported["text"] and "/files/" in exported["text"],
              "export rewrites image ref to files path")
        check("| 苹果 | 3 |" in exported["text"], "export keeps markdown body")

        # --- note 2 + filters --------------------------------------------
        cdp.eval("document.getElementById('new-note').click(); true")
        cdp.wait_for("document.getElementById('title').value === ''", "note 2 editor")
        cdp.eval("window.__set('title', '第二篇'); window.__set('body', '普通内容'); true")
        cdp.eval("window.__set('tag-input', '工作'); window.__enter('tag-input'); true")
        cdp.wait_for("document.getElementById('save-state').textContent.includes('已保存')",
                     "autosave note 2")
        cdp.eval("document.querySelector('[data-tag=\"重要\"]').click(); true")
        cdp.wait_for("document.querySelectorAll('#list .note').length === 1",
                     "tag filter 重要 -> 1 note")
        cdp.eval("document.querySelector('[data-tag=\"重要\"]').click(); true")
        cdp.wait_for("document.querySelectorAll('#list .note').length === 2",
                     "tag filter cleared -> 2 notes")
        cdp.eval("document.querySelector('#folder-list [data-folder]').click(); true")
        cdp.wait_for("document.querySelectorAll('#list .note').length === 1 &&"
                     " document.querySelector('#list .note').textContent.includes('第一篇')",
                     "folder filter -> note 1")
        cdp.eval("document.getElementById('nav-all').click(); true")

        # --- FTS search ---------------------------------------------------
        cdp.eval("window.__set('search', '紫色河马'); true")
        cdp.wait_for("document.querySelectorAll('#list .note').length === 1 &&"
                     " document.querySelector('#list .note').textContent.includes('第一篇')",
                     "FTS search 紫色河马 -> note 1")
        cdp.eval("window.__set('search', ''); true")
        cdp.wait_for("document.querySelectorAll('#list .note').length === 2", "search cleared")

        # --- attachment chip delete cleans file ---------------------------
        cdp.eval("""[...document.querySelectorAll('#list .note')]
          .find(e => e.textContent.includes('第一篇')).click(); true""")
        cdp.wait_for("document.getElementById('title').value === '第一篇笔记'", "reselect note 1")
        cdp.eval("document.querySelector('[data-delfile]').click(); true")
        cdp.wait_for("!document.getElementById('body').value.includes('jm-file:')",
                     "attachment ref removed from body")
        token = cdp.eval("window.__JM_APP__.token")
        status, _ = http("GET", f"/api/projects/notes/files/{file_id}",
                         {"Authorization": f"Bearer {token}"})
        check(status == 404, "deleted attachment file is 404")
        status, _ = http("DELETE", f"/api/projects/notes/files/{file_id}")
        check(status == 401, "files DELETE without token 401")

        # --- trash: soft delete / restore / purge -------------------------
        cdp.eval("document.getElementById('delete-btn').click(); true")
        cdp.wait_for("document.querySelectorAll('#list .note').length === 1",
                     "soft delete removes from list")
        cdp.eval("document.getElementById('nav-trash').click(); true")
        cdp.wait_for("document.getElementById('trash-banner').style.display === 'flex'",
                     "trash banner shown")
        cdp.screenshot(os.path.join(ROOT, "docs/screenshots/54-notes-trash.png"))
        cdp.eval("document.getElementById('restore-btn').click(); true")
        cdp.wait_for("document.querySelectorAll('#list .note').length === 2",
                     "restore brings note back")
        # purge path: delete again, then purge, doc must be gone
        cdp.eval("""[...document.querySelectorAll('#list .note')]
          .find(e => e.textContent.includes('第一篇')).click(); true""")
        cdp.wait_for("document.getElementById('title').value === '第一篇笔记'", "reselect for purge")
        note1_id = cdp.eval("document.querySelector('#list .note.selected').dataset.id")
        cdp.eval("document.getElementById('delete-btn').click(); true")
        cdp.eval("document.getElementById('nav-trash').click(); true")
        cdp.wait_for("document.getElementById('trash-banner').style.display === 'flex'",
                     "trash again")
        cdp.eval("document.getElementById('purge-btn').click(); true")
        cdp.wait_for("document.getElementById('cnt-trash').textContent === '0'",
                     "purge empties trash")
        status, _ = http("GET", f"/api/projects/notes/collections/notes/{note1_id}",
                         {"Authorization": f"Bearer {token}"})
        check(status == 404, "purged note doc is 404")

        print("ALL PASS")
    finally:
        if chrome:
            chrome.terminate()
        daemon.terminate()


if __name__ == "__main__":
    main()
