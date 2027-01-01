#!/usr/bin/env python3
"""One-command full verification round for jmspace.

Runs, in order:
  1. cargo build --workspace + cargo test --workspace
  2. SDK tests (node packages/sdk/test/integration.mjs + scaffold.mjs)
  3. Every daemon-only scripts/verify_*.py (self-contained: each
     spawns its own jm-daemon on a scratch port/data dir)
  4. Every shell scripts/verify_*.py under a managed harness:
     Xvfb :99 (1400x950), mock_llm.py on 11499, a static server on
     8899 (agent test page + Alpha/Beta pages; paused for
     verify_store, which binds 8899 itself), and a fresh shell +
     JM_DATA_DIR per script (shell auto-spawns the daemon on 8787).
     verify_settings_playground and verify_package run phase1,
     restart the shell on the same data dir/HOME, then phase2.
     verify_package uses the newest dist-package/*-linux-*/ build;
     SKIP (not FAIL) when no package exists — build one with
     scripts/package.sh. --strict turns SKIP into FAIL.

Prints a summary table (name / status / seconds) and exits 1 if
anything FAILed. Per-check logs land in --log-dir
(default /tmp/jm-verify-all/logs); the tail of a failing log is
printed inline.

Usage:
  python3 scripts/verify_all.py [--only SUBSTR] [--skip-shell]
      [--skip-package] [--skip-cargo] [--strict] [--list]
      [--timeout SECONDS] [--log-dir DIR]

Ports 8787/8899/9222/11499 must be free (a leftover daemon/shell
from a crashed run will be reported, not killed).
"""
import argparse
import glob
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SCRIPTS = os.path.join(ROOT, "scripts")

DAEMON_SCRIPTS = [
    "verify_ai_stream", "verify_apikeys", "verify_auth_email",
    "verify_backup", "verify_bitable_ops", "verify_console_standalone",
    "verify_fn_modules", "verify_forks", "verify_logs", "verify_mcp",
    "verify_messaging", "verify_notes", "verify_oauth",
    "verify_query_fts", "verify_realtime", "verify_security",
    "verify_tasks", "verify_todo", "verify_user_auth",
]
# Shell scripts in run order; settings_playground/package are
# two-phase (handled specially), the rest are single runs.
SHELL_SCRIPTS = [
    "verify_ui", "verify_launcher", "verify_agent",
    "verify_agent_plan", "verify_appgen", "verify_install_origin",
    "verify_store", "verify_history_bookmarks",
    "verify_downloads_find_zoom", "verify_clipboard",
    "verify_settings_playground",
    "verify_package",
]


def base_env():
    env = dict(os.environ)
    cargo_bin = os.path.expanduser("~/.cargo/bin")
    if os.path.isdir(cargo_bin) and cargo_bin not in env.get("PATH", ""):
        env["PATH"] = cargo_bin + ":" + env.get("PATH", "")
    env.setdefault("CEF_PATH", os.path.expanduser("~/.local/share/cef"))
    return env


def port_free(port):
    with socket.socket() as s:
        s.settimeout(0.3)
        return s.connect_ex(("127.0.0.1", port)) != 0


def wait_http(url, timeout=30):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            with urllib.request.urlopen(url, timeout=2) as r:
                if r.status == 200:
                    return True
        except Exception:
            pass
        time.sleep(0.3)
    return False


def wait_port_free(port, timeout=15):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if port_free(port):
            return True
        time.sleep(0.3)
    return False


class Runner:
    def __init__(self, args):
        self.args = args
        self.results = []  # (name, status, seconds)
        os.makedirs(args.log_dir, exist_ok=True)

    def run(self, name, cmd, env=None, cwd=ROOT):
        if self.args.only and self.args.only not in name:
            return True
        log_path = os.path.join(self.args.log_dir, name + ".log")
        start = time.time()
        with open(log_path, "w") as log:
            try:
                proc = subprocess.run(
                    cmd, cwd=cwd, env=env or base_env(),
                    stdout=log, stderr=subprocess.STDOUT,
                    timeout=self.args.timeout)
                rc = proc.returncode
            except subprocess.TimeoutExpired:
                rc = -1
                log.write(f"\nTIMEOUT after {self.args.timeout}s\n")
        secs = time.time() - start
        status = "PASS" if rc == 0 else "FAIL"
        self.results.append((name, status, secs))
        print(f"[{status}] {name} ({secs:.0f}s)", flush=True)
        if rc != 0:
            with open(log_path) as f:
                tail = f.read().splitlines()[-25:]
            print("  | " + "\n  | ".join(tail), flush=True)
        return rc == 0

    def skip(self, name, reason):
        if self.args.only and self.args.only not in name:
            return
        self.results.append((name, "SKIP", 0))
        print(f"[SKIP] {name}: {reason}", flush=True)


class ShellHarness:
    """Xvfb + mock LLM + static server + per-script shell lifecycle."""

    def __init__(self, runner):
        self.runner = runner
        self.procs = []
        self.static = None
        self.static_dir = tempfile.mkdtemp(prefix="jm-verify-static-")
        shutil.copy(os.path.join(SCRIPTS, "agent_test_page.html"),
                    self.static_dir)
        for name, title in (("alpha", "Alpha Page"), ("beta", "Beta Page")):
            with open(os.path.join(self.static_dir, f"{name}.html"), "w") as f:
                f.write(f"<!doctype html><title>{title}</title>"
                        f"<h1>{title}</h1>")

    def start_infra(self):
        env = base_env()
        if not os.path.exists("/tmp/.X11-unix/X99"):
            xvfb = subprocess.Popen(
                ["Xvfb", ":99", "-screen", "0", "1400x950x24"],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            self.procs.append(xvfb)
            for _ in range(50):
                if os.path.exists("/tmp/.X11-unix/X99"):
                    break
                time.sleep(0.2)
        mock = subprocess.Popen(
            [sys.executable, os.path.join(SCRIPTS, "mock_llm.py"), "11499"],
            cwd=ROOT, env=env,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.procs.append(mock)
        if not wait_http("http://127.0.0.1:11499/v1/models", 10):
            # mock may not implement /v1/models; a TCP accept is enough
            if port_free(11499):
                raise RuntimeError("mock_llm did not start on 11499")

    def set_static(self, on):
        if on and self.static is None:
            self.static = subprocess.Popen(
                [sys.executable, "-m", "http.server", "8899",
                 "--bind", "127.0.0.1", "--directory", self.static_dir],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            if not wait_http("http://127.0.0.1:8899/alpha.html", 10):
                raise RuntimeError("static server did not start on 8899")
        elif not on and self.static is not None:
            self.static.terminate()
            self.static.wait(timeout=5)
            self.static = None
            wait_port_free(8899)

    def shell_env(self, data_dir, extra=None):
        env = base_env()
        env.update({
            "DISPLAY": ":99",
            "JM_DATA_DIR": data_dir,
            "JM_APPS_DIR": os.path.join(ROOT, "apps"),
            "JM_AI_BASE_URL": "http://127.0.0.1:11499/v1",
            "JM_AI_MODEL": "mock-1",
            "JM_AI_API_KEY": "test-key",
            "JM_DOWNLOAD_DIR": os.path.join(data_dir, "downloads"),
            "JM_STORE_ALLOW_INSECURE": "1",
            "JM_STORE_GITHUB_BASE": "http://127.0.0.1:8899",
            "LD_LIBRARY_PATH": env["CEF_PATH"] + ":" +
                env.get("LD_LIBRARY_PATH", ""),
        })
        if extra:
            env.update(extra)
        return env

    def start_shell(self, cmd, env):
        proc = subprocess.Popen(
            cmd, cwd=ROOT, env=env, start_new_session=True,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if not wait_http("http://127.0.0.1:9222/json/version", 40):
            self.stop_shell(proc)
            raise RuntimeError("shell CDP did not come up on 9222")
        if not wait_http("http://127.0.0.1:8787/health", 40):
            self.stop_shell(proc)
            raise RuntimeError("daemon did not come up on 8787")
        return proc

    def stop_shell(self, proc):
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except (ProcessLookupError, PermissionError):
            pass
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
            proc.wait(timeout=10)
        # The shell kills the daemon it spawned; give the port a
        # moment, then force-kill any leftover daemon on 8787.
        if not wait_port_free(8787, 10):
            subprocess.run(["pkill", "-f", "jm-daemon.*8787"],
                           capture_output=True)
            wait_port_free(8787, 10)
        wait_port_free(9222, 10)

    def run_shell_script(self, name):
        if self.runner.args.only and self.runner.args.only not in name:
            return
        self.set_static(name != "verify_store")
        data_dir = tempfile.mkdtemp(prefix=f"jm-verify-{name}-")
        env = self.shell_env(data_dir)
        shell_cmd = [os.path.join(ROOT, "target/debug/base-shell"),
                     "--no-sandbox", "--remote-debugging-port=9222"]
        script = os.path.join(SCRIPTS, name + ".py")
        try:
            if name == "verify_settings_playground":
                proc = self.start_shell(shell_cmd, env)
                ok = self.runner.run(name + "-phase1",
                                     [sys.executable, script, "phase1"], env)
                self.stop_shell(proc)
                proc = self.start_shell(shell_cmd, env)
                ok2 = self.runner.run(name + "-phase2",
                                      [sys.executable, script, "phase2"], env)
                self.stop_shell(proc)
                return ok and ok2
            proc = self.start_shell(shell_cmd, env)
            try:
                return self.runner.run(name, [sys.executable, script], env)
            finally:
                self.stop_shell(proc)
        except RuntimeError as e:
            self.runner.results.append((name, "FAIL", 0))
            print(f"[FAIL] {name}: harness: {e}", flush=True)
            return False

    def run_package(self):
        name = "verify_package"
        if self.runner.args.only and self.runner.args.only not in name:
            return
        pkgs = sorted(glob.glob(os.path.join(
            ROOT, "dist-package", "jmspace-*-linux-*")))
        pkgs = [p for p in pkgs if os.path.isdir(p)]
        if not pkgs:
            self.runner.skip(name, "no dist-package build "
                             "(run scripts/package.sh)")
            return
        pkg = pkgs[-1]
        wrapper = os.path.join(pkg, "jmspace.sh")
        shell_cmd = [wrapper if os.path.exists(wrapper)
                     else os.path.join(pkg, "base-shell"),
                     "--no-sandbox", "--remote-debugging-port=9222"]
        home = tempfile.mkdtemp(prefix="jm-verify-pkg-home-")
        self.set_static(True)
        env = self.shell_env(os.path.join(home, ".local/share/jmspace"),
                             {"HOME": home, "JM_PKG_HOME": home})
        # The package must resolve its own apps/daemon, not the repo's,
        # and first-run must see AI unconfigured (phase1 asserts the
        # settings form starts empty, then saves the mock config).
        env.pop("JM_APPS_DIR", None)
        env.pop("JM_DATA_DIR", None)
        for k in ("JM_AI_BASE_URL", "JM_AI_MODEL", "JM_AI_API_KEY"):
            env.pop(k, None)
        script = os.path.join(SCRIPTS, name + ".py")
        try:
            proc = self.start_shell(shell_cmd, env)
            ok = self.runner.run(name + "-phase1",
                                 [sys.executable, script, "phase1"], env)
            self.stop_shell(proc)
            proc = self.start_shell(shell_cmd, env)
            ok2 = self.runner.run(name + "-phase2",
                                  [sys.executable, script, "phase2"], env)
            self.stop_shell(proc)
            return ok and ok2
        except RuntimeError as e:
            self.runner.results.append((name, "FAIL", 0))
            print(f"[FAIL] {name}: harness: {e}", flush=True)
            return False

    def stop_infra(self):
        self.set_static(False)
        for proc in self.procs:
            proc.terminate()
        for proc in self.procs:
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--only", help="only run checks whose name contains this")
    ap.add_argument("--skip-shell", action="store_true")
    ap.add_argument("--skip-package", action="store_true")
    ap.add_argument("--skip-cargo", action="store_true")
    ap.add_argument("--strict", action="store_true",
                    help="treat SKIP as FAIL")
    ap.add_argument("--list", action="store_true")
    ap.add_argument("--timeout", type=int, default=600,
                    help="per-check timeout seconds (default 600)")
    ap.add_argument("--log-dir", default="/tmp/jm-verify-all/logs")
    args = ap.parse_args()

    if args.list:
        print("cargo-build\ncargo-test\nsdk-integration\nsdk-scaffold")
        print("\n".join(DAEMON_SCRIPTS + SHELL_SCRIPTS))
        return 0

    busy = [p for p in (8787, 8899, 9222, 11499) if not port_free(p)]
    if busy and not args.skip_shell:
        print(f"error: ports busy {busy} — leftover daemon/shell/mock? "
              "Stop them first (verify_all will not kill foreign "
              "processes).", file=sys.stderr)
        return 2

    runner = Runner(args)
    if not args.skip_cargo:
        runner.run("cargo-build", ["cargo", "build", "--workspace"])
        runner.run("cargo-test", ["cargo", "test", "--workspace"])
    runner.run("sdk-integration",
               ["node", "packages/sdk/test/integration.mjs"])
    runner.run("sdk-scaffold", ["node", "packages/sdk/test/scaffold.mjs"])
    for name in DAEMON_SCRIPTS:
        runner.run(name, [sys.executable,
                          os.path.join(SCRIPTS, name + ".py")])

    if not args.skip_shell:
        harness = ShellHarness(runner)
        try:
            harness.start_infra()
            for name in SHELL_SCRIPTS:
                if name == "verify_package":
                    if not args.skip_package:
                        harness.run_package()
                else:
                    harness.run_shell_script(name)
        finally:
            harness.stop_infra()

    print("\n=== summary ===")
    width = max((len(n) for n, _, _ in runner.results), default=0)
    for name, status, secs in runner.results:
        print(f"{name:<{width}}  {status:<4}  {secs:6.0f}s")
    counts = {}
    for _, status, _ in runner.results:
        counts[status] = counts.get(status, 0) + 1
    print(" ".join(f"{k}={v}" for k, v in sorted(counts.items())),
          f" logs: {args.log_dir}")
    failed = counts.get("FAIL", 0) + (counts.get("SKIP", 0)
                                      if args.strict else 0)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
