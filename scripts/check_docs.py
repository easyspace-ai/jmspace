#!/usr/bin/env python3
"""Docs consistency check: route coverage + relative link integrity.

- Extracts every route path literal from crates/jm-daemon/src/main.rs
  and asserts each is mentioned in docs/daemon/*.md (console-internal
  routes may be covered by the /api/console/ prefix note).
- Checks every relative Markdown link under docs/daemon/ and the
  README docs links resolve to existing files (anchors ignored).
Exit 1 with a report on any miss.
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DOCS = ROOT / "docs" / "daemon"

src = (ROOT / "crates/jm-daemon/src/main.rs").read_text()
routes = sorted(set(re.findall(r'"(/[a-z0-9/_\-{}*]+)"', src)))
# Non-route literals that share the pattern.
routes = [r for r in routes if r not in ("/api/", "/auth/", "/dev/urandom", "/{rest}", "/{r}", "/apps/{label}/")]
# Trailing-slash twins share the handler/docs of the bare route.
routes = [r for r in routes if not (r.endswith("/") and r[:-1] in routes)]

doc_text = "\n".join(p.read_text() for p in sorted(DOCS.glob("*.md")))

def covered(route: str) -> bool:
    if route in doc_text:
        return True
    # Placeholder variants / concrete examples in prose:
    # {project} may appear as {p} or a concrete name like demo.
    pattern = re.escape(route)
    pattern = re.sub(r"\\\{[^}]+\\\}", r"(?:\\{[^}/]+\\}|[A-Za-z0-9_\\-\\.]+)", pattern)
    if re.search(pattern, doc_text):
        return True
    # Console-internal API is documented as one prefix surface.
    if route.startswith("/api/console/") and "/api/console/" in doc_text:
        return True
    # Suffix shorthand under a stated base, e.g. auth table rows
    # (`/register` under /api/projects/{p}/auth) or `…/mail/logs`.
    for prefix in ("/api/projects/{project}", "/api/projects/{project}/auth",
                   "/api/backups/{project}", "/api/apps"):
        if route.startswith(prefix + "/"):
            tail = route[len(prefix):]
            if f"`{tail}`" in doc_text or ("…" + tail) in doc_text:
                return True
    return False

missing = [r for r in routes if not covered(r)]

link_re = re.compile(r"\[[^\]]*\]\(([^)]+)\)")
dead = []
for md in list(DOCS.glob("*.md")) + [ROOT / "README.md"]:
    for target in link_re.findall(md.read_text()):
        if target.startswith(("http://", "https://", "#", "mailto:")):
            continue
        path_part = target.split("#")[0]
        if not path_part:
            continue
        if not (md.parent / path_part).resolve().exists():
            dead.append(f"{md.relative_to(ROOT)} -> {target}")

print(f"routes: {len(routes)}, uncovered: {len(missing)}")
for r in missing:
    print(f"  UNCOVERED {r}")
print(f"dead links: {len(dead)}")
for d in dead:
    print(f"  DEAD {d}")
sys.exit(1 if (missing or dead) else 0)
