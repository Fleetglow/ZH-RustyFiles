#!/usr/bin/env python3
"""Turns the MIT-licensed themes of Zed's extension registry into rustyfiles store themes.

    python scripts/zed_themes.py [--cache DIR] [--jobs N] [--limit N]

What it does (Python 3 standard library only; GitHub API calls go through the `gh` CLI so they are authenticated):

1. reads github.com/zed-industries/extensions: extensions.toml (the extensions, their `path`) and the tree of the repository (each
   extension is a submodule: its commit), and .gitmodules (its repository);
2. keeps the extensions whose repository GitHub calls MIT *and* whose LICENSE file (the one at the extension's path, else the
   repository's) reads as the MIT licence; anything unclear is skipped and counted;
3. downloads each `themes/*.json` of those (a Zed theme family: {"themes": [{"name", "appearance", "style"}]}) and converts every
   variant to a rustyfiles `theme.toml` (docs/themes.md; the palette's keys are crates/rf-app/src/themes.rs COLOR_KEYS);
4. writes themes/zed/<extension-id>--<variant>/{theme.toml, LICENSE, SOURCE.txt} (the folder is replaced as a whole) and rewrites
   the community part of themes.json: the entries that are not `by: community` stay first and unchanged.

Run it again at any time: it replaces what it made. --cache keeps the API answers and downloads so a rerun is quick.
"""
import argparse
import colorsys
import concurrent.futures as cf
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tomllib
import urllib.request
from collections import Counter

REGISTRY = "zed-industries/extensions"
RAW = "https://raw.githubusercontent.com/gelenmedya/rustyfiles/main/themes/zed"
ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))

COLOR_KEYS = [
    "window_bg", "titlebar_bg", "sidebar_bg", "content_bg", "card_bg", "bar_bg", "tile_bg", "tile_hover", "border", "divider", "text",
    "text_secondary", "text_tertiary", "accent", "accent_text", "hover", "pressed", "selection", "selection_border", "tab_active",
    "danger",
]

CACHE = None


# ------------------------------------------------------------------ GitHub access

def gh_api(args, stdin=None):
    """`gh api ...` -> stdout text ('' when it fails)."""
    r = subprocess.run(["gh", "api"] + args, input=stdin, capture_output=True, text=True, encoding="utf-8")
    if r.returncode != 0 and not r.stdout.strip():
        return ""
    return r.stdout


def cached(key, fn):
    if CACHE:
        p = os.path.join(CACHE, hashlib.sha1(key.encode()).hexdigest())
        if os.path.exists(p):
            with open(p, encoding="utf-8") as f:
                return f.read()
    v = fn()
    if CACHE and v:
        with open(p, "w", encoding="utf-8") as f:
            f.write(v)
    return v


def gh_json(args, key=None):
    text = cached(key or " ".join(args), lambda: gh_api(args))
    try:
        return json.loads(text) if text else None
    except ValueError:
        return None


def fetch_raw(owner, repo, sha, path):
    """A file at a commit, from raw.githubusercontent.com (bytes, or None)."""
    url = f"https://raw.githubusercontent.com/{owner}/{repo}/{sha}/{path}"

    def go():
        for _ in range(3):
            try:
                with urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": "rustyfiles-zed-themes"}), timeout=30) as r:
                    return r.read().decode("utf-8", "replace")
            except Exception:
                continue
        return ""

    t = cached("raw:" + url, go)
    return t if t else None


# ------------------------------------------------------------------ the registry

def read_registry():
    ext_toml = gh_api([f"repos/{REGISTRY}/contents/extensions.toml", "-H", "Accept: application/vnd.github.raw"])
    gitmodules = gh_api([f"repos/{REGISTRY}/contents/.gitmodules", "-H", "Accept: application/vnd.github.raw"])
    tree = gh_json([f"repos/{REGISTRY}/git/trees/main?recursive=1"])
    if not ext_toml or not gitmodules or not tree:
        sys.exit("could not read Zed's registry through `gh` (is it logged in?)")
    exts = tomllib.loads(ext_toml)
    urls = {}
    for m in re.finditer(r'\[submodule "([^"]+)"\]\s*path\s*=\s*(\S+)\s*url\s*=\s*(\S+)', gitmodules):
        urls[m.group(2)] = m.group(3)
    shas = {t["path"]: t["sha"] for t in tree.get("tree", []) if t.get("type") == "commit"}
    out = []
    for ext_id, e in exts.items():
        sub = e.get("submodule", "")
        m = re.match(r"https?://github\.com/([^/]+)/([^/]+?)(?:\.git)?/?$", urls.get(sub, ""))
        out.append({"id": ext_id, "submodule": sub, "path": (e.get("path") or "").strip("/"), "owner": m.group(1) if m else None,
                    "repo": m.group(2) if m else None, "sha": shas.get(sub)})
    return out


def repo_licenses(exts):
    """spdx id of each repository, by GraphQL in batches (one call per 40 repositories)."""
    repos = sorted({(e["owner"], e["repo"]) for e in exts if e["owner"]})
    lic = {}
    for i in range(0, len(repos), 40):
        chunk = repos[i:i + 40]
        q = "query {" + " ".join(
            f'r{j}: repository(owner: {json.dumps(o)}, name: {json.dumps(n)}) {{ licenseInfo {{ spdxId }} }}' for j, (o, n) in enumerate(chunk)) + "}"
        d = gh_json(["graphql", "-f", "query=" + q], key="gql:" + q)
        data = (d or {}).get("data") or {}
        for j, rn in enumerate(chunk):
            r = data.get(f"r{j}")
            lic[rn] = (r.get("licenseInfo") or {}).get("spdxId") if r else None
    return lic


# ------------------------------------------------------------------ colours

def parse_color(s):
    """'#rgb', '#rrggbb', '#rrggbbaa' -> (r, g, b, a) 0..255, or None."""
    if not isinstance(s, str):
        return None
    h = s.strip().lstrip("#")
    if not re.fullmatch(r"[0-9a-fA-F]+", h):
        return None
    if len(h) in (3, 4):
        h = "".join(c * 2 for c in h)
    if len(h) == 6:
        h += "ff"
    if len(h) != 8:
        return None
    return tuple(int(h[i:i + 2], 16) for i in (0, 2, 4, 6))


def fmt(c, alpha=True):
    r, g, b, a = c
    return f"#{r:02X}{g:02X}{b:02X}" + (f"{a:02X}" if alpha and a != 255 else "")


def over(top, bottom):
    """top composited on an opaque bottom -> opaque."""
    a = top[3] / 255
    return tuple(round(top[i] * a + bottom[i] * (1 - a)) for i in range(3)) + (255,)


def mix(a, b, t):
    return tuple(round(a[i] * (1 - t) + b[i] * t) for i in range(3)) + (255,)


def lum(c):
    def f(v):
        v /= 255
        return v / 12.92 if v <= 0.03928 else ((v + 0.055) / 1.055) ** 2.4
    return 0.2126 * f(c[0]) + 0.7152 * f(c[1]) + 0.0722 * f(c[2])


def contrast(a, b):
    la, lb = lum(a), lum(b)
    if la < lb:
        la, lb = lb, la
    return (la + 0.05) / (lb + 0.05)


def with_alpha(c, a):
    return (c[0], c[1], c[2], a)


def ensure_contrast(fg, bg, want):
    """fg moved toward black or white (whichever helps) until it reads on bg at `want`; (colour, ok)."""
    if contrast(fg, bg) >= want:
        return fg, True
    target = (255, 255, 255, 255) if lum(bg) < 0.4 else (0, 0, 0, 255)
    for i in range(1, 21):
        c = mix(fg, target, i / 20)
        if contrast(c, bg) >= want:
            return c, True
    return fg, False


# ------------------------------------------------------------------ Zed theme -> rustyfiles theme

def first(style, *keys):
    for k in keys:
        c = parse_color(style.get(k))
        if c:
            return c
    return None


def convert(style):
    """One Zed `style` -> ({key: colour}, None) or (None, why not)."""
    players = style.get("players") or []
    p0 = players[0] if players and isinstance(players[0], dict) else {}

    content = first(style, "editor.background", "background", "surface.background")
    window = first(style, "background", "editor.background", "surface.background")
    if not content or not window:
        return None, "no background colour"
    content = over(content, window if window[3] == 255 else (0, 0, 0, 255))
    window = over(window, (0, 0, 0, 255))

    def solid(c, base):
        return over(c, base) if c else None

    title = solid(first(style, "title_bar.background"), window) or window
    side = solid(first(style, "panel.background", "surface.background"), window) or window
    card = solid(first(style, "elevated_surface.background", "surface.background", "panel.background"), window) or mix(window, content, 0.5)
    bar = solid(first(style, "status_bar.background", "title_bar.background"), window) or title
    tile = solid(first(style, "element.background"), card) or card
    tab = solid(first(style, "tab.active_background", "editor.background"), window) or content

    text = first(style, "text", "editor.foreground", "terminal.foreground")
    if not text:
        return None, "no text colour"
    text = over(text, content)
    text, ok = ensure_contrast(text, content, 4.5)
    if not ok or contrast(text, content) < 4.5:
        return None, f"text on the editor background has contrast {contrast(text, content):.1f} (< 4.5)"
    sec = first(style, "text.muted")
    sec = over(sec, content) if sec else mix(text, content, 0.35)
    sec, _ = ensure_contrast(sec, content, 4.5)
    ter = first(style, "text.placeholder", "text.disabled")
    ter = over(ter, content) if ter else mix(text, content, 0.55)
    ter, _ = ensure_contrast(ter, content, 3.0)

    accent = first(style, "text.accent") or (parse_color(p0.get("cursor")) if p0 else None) or first(style, "terminal.ansi.blue", "link_text.hover")
    if not accent:
        accent = parse_color(p0.get("background")) if p0 else None
    if not accent:
        return None, "no accent colour"
    accent = over(accent, content)
    accent, _ = ensure_contrast(accent, content, 3.0)
    accent_text = (0, 0, 0, 255) if contrast((0, 0, 0, 255), accent) >= contrast((255, 255, 255, 255), accent) else (255, 255, 255, 255)

    border = first(style, "border") or mix(content, text, 0.15)
    divider = first(style, "border.variant") or with_alpha(border, 0x80)
    danger = first(style, "error", "terminal.ansi.red") or (0xD1, 0x34, 0x38, 255)
    danger = over(danger, content)
    danger, _ = ensure_contrast(danger, content, 3.0)

    # hover and pressed are laid over a background (the built-in themes use a few percent of the text colour): a solid colour
    # from Zed would hide what is under it, so a solid one becomes the text colour at a low alpha.
    hov = first(style, "element.hover")
    prs = first(style, "element.active")
    hover = hov if hov and hov[3] < 255 else with_alpha(text, 0x14)
    pressed = prs if prs and prs[3] < 255 else with_alpha(text, 0x26)
    tile_hover = solid(hov, tile) or mix(tile, text, 0.08)
    sel = first(style, "element.selected") or with_alpha(accent, 0x38)

    out = {
        "window_bg": window, "titlebar_bg": title, "sidebar_bg": side, "content_bg": content, "card_bg": card, "bar_bg": bar,
        "tile_bg": tile, "tile_hover": tile_hover, "border": border, "divider": divider, "text": text, "text_secondary": sec,
        "text_tertiary": ter, "accent": accent, "accent_text": accent_text, "hover": hover, "pressed": pressed, "selection": sel,
        "selection_border": accent, "tab_active": tab, "danger": danger,
    }
    assert set(out) == set(COLOR_KEYS)
    return out, None


def toml_text(colors, header):
    lines = [f"# {h}" for h in header] + [""]
    for table in ("dark", "light"):
        lines.append(f"[{table}]")
        lines += [f'{k} = "{fmt(colors[k])}"' for k in COLOR_KEYS]
        lines.append("")
    return "\n".join(lines)


# ------------------------------------------------------------------ JSON with comments

def load_jsonc(text):
    text = text.lstrip("﻿")
    try:
        return json.loads(text)
    except ValueError:
        pass
    out, i, n, in_str = [], 0, len(text), False
    while i < n:
        c = text[i]
        if in_str:
            out.append(c)
            if c == "\\" and i + 1 < n:
                out.append(text[i + 1])
                i += 1
            elif c == '"':
                in_str = False
        elif c == '"':
            in_str = True
            out.append(c)
        elif text.startswith("//", i):
            while i < n and text[i] != "\n":
                i += 1
            continue
        elif text.startswith("/*", i):
            j = text.find("*/", i + 2)
            i = n if j < 0 else j + 2
            continue
        else:
            out.append(c)
        i += 1
    s = re.sub(r",(\s*[}\]])", r"\1", "".join(out))
    return json.loads(s)


# ------------------------------------------------------------------ per extension

def slug(s):
    s = re.sub(r"[^a-z0-9]+", "-", s.lower()).strip("-")
    return s or "theme"


def looks_mit(text):
    t = " ".join((text or "").split()).lower()
    return "permission is hereby granted, free of charge" in t and "the software is provided \"as is\"" in t and "merchantab" in t


def find_license(tree_paths, base):
    """The LICENSE file in folder `base` of a repository tree ('' = root)."""
    for p in tree_paths:
        d, _, name = p.rpartition("/")
        if d == base and re.fullmatch(r"(?i)(licen[cs]e|copying)(\.(md|txt))?", name):
            return p
    return None


def copyright_of(text):
    for line in text.splitlines():
        if re.match(r"(?i)\s*copyright\b", line):
            return line.strip()
    return ""


def authors_of(ext_toml):
    try:
        a = tomllib.loads(ext_toml).get("authors") or []
    except Exception:
        return []
    names = [re.sub(r"\s*<[^>]*>", "", x).strip() for x in a if isinstance(x, str)]
    return [n for n in names if n]


def process(e, skipped):
    """-> list of theme dicts for one extension, or [] (with the reason counted in `skipped`)."""
    base = e["path"]
    tree = gh_json([f"repos/{e['owner']}/{e['repo']}/git/trees/{e['sha']}?recursive=1"])
    if not tree or "tree" not in tree:
        skipped["repository tree not readable"] += 1
        return []
    paths = [t["path"] for t in tree["tree"] if t["type"] == "blob"]
    prefix = (base + "/") if base else ""
    files = sorted(p for p in paths if p.startswith(prefix + "themes/") and p.count("/") == prefix.count("/") + 1 and p.endswith(".json"))
    if not files:
        skipped["no themes/*.json"] += 1
        return []
    lic_path = find_license(paths, base) or find_license(paths, "")
    lic_text = fetch_raw(e["owner"], e["repo"], e["sha"], lic_path) if lic_path else None
    if not lic_text:
        skipped["MIT by GitHub but no readable licence file"] += 1
        return []
    if not looks_mit(lic_text):
        skipped["licence file is not the MIT text"] += 1
        return []
    ext_toml = fetch_raw(e["owner"], e["repo"], e["sha"], prefix + "extension.toml") or ""
    authors = authors_of(ext_toml) or [e["owner"]]
    author = ", ".join(authors[:3])
    out = []
    used = set()
    for f in files:
        raw = fetch_raw(e["owner"], e["repo"], e["sha"], f)
        try:
            fam = load_jsonc(raw) if raw else None
        except ValueError:
            fam = None
        if not fam or not isinstance(fam.get("themes"), list):
            skipped["theme file not readable"] += 1
            continue
        for v in fam["themes"]:
            name = (v.get("name") or "").strip() if isinstance(v, dict) else ""
            style = v.get("style") if isinstance(v, dict) else None
            if not name or not isinstance(style, dict):
                skipped["variant without name or style"] += 1
                continue
            appearance = "light" if str(v.get("appearance", "")).lower() == "light" else "dark"
            colors, why = convert(style)
            if not colors:
                skipped["variant skipped: " + re.sub(r"[\d.]+ \(", "x (", why)] += 1
                print(f"  skip {e['id']} / {name}: {why}", file=sys.stderr)
                continue
            tid = f"{e['id']}--{slug(name)}"
            if len(tid) > 64:
                tid = tid[:55] + "-" + hashlib.sha1(tid.encode()).hexdigest()[:8]
            n = 2
            base_id = tid
            while tid in used:
                tid = f"{base_id}-{n}"
                n += 1
            used.add(tid)
            repo_url = f"https://github.com/{e['owner']}/{e['repo']}"
            header = [f"{name}: a {appearance} theme by {author}, converted from its Zed theme.",
                      f"Source: {repo_url} ({f}), MIT licence (see LICENSE next to this file).",
                      "The colours are in both tables: the theme keeps its look whatever the system mode."]
            out.append({
                "id": tid, "name": name, "author": author, "appearance": appearance, "colors": colors,
                "toml": toml_text(colors, header), "license": lic_text if lic_text.endswith("\n") else lic_text + "\n",
                "source": f"Repository: {repo_url}\nFile: {f}\nCommit: {e['sha']}\nZed extension: {e['id']}\nLicence: MIT ({copyright_of(lic_text) or 'see LICENSE'})\n",
            })
    return out


# ------------------------------------------------------------------ main

def main():
    global CACHE
    ap = argparse.ArgumentParser()
    ap.add_argument("--cache")
    ap.add_argument("--jobs", type=int, default=8)
    ap.add_argument("--limit", type=int, default=0, help="only the first N extensions (for trying)")
    a = ap.parse_args()
    if a.cache:
        CACHE = os.path.abspath(a.cache)
        os.makedirs(CACHE, exist_ok=True)

    exts = read_registry()
    if a.limit:
        exts = exts[:a.limit]
    skipped = Counter()
    github = [e for e in exts if e["owner"] and e["sha"]]
    skipped["not on GitHub or no commit"] += len(exts) - len(github)
    lic = repo_licenses(github)
    mit = []
    for e in github:
        spdx = lic.get((e["owner"], e["repo"]))
        if spdx == "MIT":
            mit.append(e)
        else:
            skipped[f"repository licence is {spdx or 'none/unclear'}"] += 1
    print(f"{len(exts)} extensions, {len(mit)} with an MIT repository", file=sys.stderr)

    themes = []
    with_themes = 0
    with cf.ThreadPoolExecutor(a.jobs) as ex:
        for res in ex.map(lambda e: process(e, skipped), mit):
            if res:
                with_themes += 1
                themes += res

    # write
    zed = os.path.join(ROOT, "themes", "zed")
    shutil.rmtree(zed, ignore_errors=True)
    entries = []
    for t in sorted(themes, key=lambda t: t["id"]):
        d = os.path.join(zed, t["id"])
        os.makedirs(d)
        for fn, key in (("theme.toml", "toml"), ("LICENSE", "license"), ("SOURCE.txt", "source")):
            with open(os.path.join(d, fn), "w", encoding="utf-8", newline="\n") as f:
                f.write(t[key])
        sha = hashlib.sha256(t["toml"].encode("utf-8")).hexdigest()
        c = t["colors"]
        # the strip is ground, card, accent: a theme whose card is its ground shows its hover tone instead, so the strip has depth
        second = c["card_bg"] if fmt(c["card_bg"], False) != fmt(c["window_bg"], False) else c["tile_hover"]
        entries.append({
            "id": t["id"], "name": t["name"], "author": t["author"], "by": "community", "version": "1.0.0",
            "appearance": t["appearance"],
            "description": f"Zed theme by {t['author']}",
            "colors": [fmt(c["window_bg"], False), fmt(second, False), fmt(c["accent"], False)],
            "file": {"url": f"{RAW}/{t['id']}/theme.toml", "sha256": sha},
        })
    mp = os.path.join(ROOT, "themes.json")
    with open(mp, encoding="utf-8") as f:
        manifest = json.load(f)
    ours = [x for x in manifest["themes"] if x.get("by") != "community"]
    for x in ours:  # the two of ours say which side they lead with, for the store's Dark / Light filter
        x.setdefault("appearance", "light" if x["id"] == "glacier" else "dark")
    manifest["themes"] = ours + entries
    with open(mp, "w", encoding="utf-8", newline="\n") as f:
        json.dump(manifest, f, indent=2, ensure_ascii=False)
        f.write("\n")

    size = sum(os.path.getsize(os.path.join(r, n)) for r, _, ns in os.walk(zed) for n in ns)
    print("\n== summary ==")
    print(f"extensions seen:            {len(exts)}")
    print(f"MIT repositories:           {len(mit)}")
    print(f"MIT extensions with themes: {with_themes}")
    print(f"variants written:           {len(entries)}  (dark {sum(1 for x in entries if x['appearance'] == 'dark')}, light {sum(1 for x in entries if x['appearance'] == 'light')})")
    print(f"bytes in themes/zed:        {size}")
    print("skipped:")
    for k, v in skipped.most_common():
        print(f"  {v:5d}  {k}")


if __name__ == "__main__":
    main()
