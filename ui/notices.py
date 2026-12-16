#!/usr/bin/env python3
"""Prints the license notices of the third-party code in a forge binary, which must travel with it.

    ui/notices.py Cargo.toml x86_64-unknown-linux-musl            the command
    ui/notices.py ui/Cargo.toml x86_64-unknown-linux-gnu          the desktop app
    ui/notices.py --exe ui/Cargo.toml x86_64-pc-windows-gnu Cargo.toml x86_64-unknown-linux-musl
                                                                  forge.exe; build-windows.sh runs this one

Run it with the cargo that built the binary: the standard library's notices come from there.
"""

import html
import json
import re
import subprocess
import sys
import tarfile
from pathlib import Path

UI = Path(__file__).resolve().parent
LICENSE = re.compile(r"(licen[sc]e|copying|copyright|notice|unlicense)", re.I)
# Crates without their text: ours, or one whose license is printed for another crate (the MPL, the Apache license).
NO_TEXT = {"selectors", "winapi-x86_64-pc-windows-gnu"}

parts = []  # (name, license, where its source is, [texts])


def add(name, license, source, texts):
    parts.append((name, license, source, [t.replace("\r", "").strip("\n") for t in texts]))


def crates(manifest, target):
    meta = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target, "--manifest-path", manifest]))
    packages = {p["id"]: p for p in meta["packages"]}
    deps = {n["id"]: [d["pkg"] for d in n["deps"] if any(k["kind"] is None for k in d["dep_kinds"])] for n in meta["resolve"]["nodes"]}
    todo, seen = [meta["resolve"]["root"]], set()
    while todo:
        if (i := todo.pop()) not in seen:
            seen.add(i)
            todo += deps[i]
    for p in (packages[i] for i in seen):
        if not p["source"]:
            continue  # forge itself
        name, root = p["name"], Path(p["manifest_path"]).parent
        files = {f for f in root.iterdir() if f.is_file() and LICENSE.match(f.name)}
        files |= {f for d in root.iterdir() if d.is_dir() and LICENSE.match(d.name) for f in d.rglob("*") if f.is_file()}
        if p["license_file"]:
            files.add(root / p["license_file"])
        if name.startswith("webview2-com"):
            files.add(UI / "licenses/webview2-com.txt")
        if not files and name not in NO_TEXT:
            sys.exit(f"{name} {p['version']} ({p['license']}) has no license text: add it to ui/licenses")
        add(f"{name} {p['version']}", p["license"], f"https://crates.io/crates/{name}/{p['version']}", [f.read_text(errors="replace") for f in sorted(files)])


def rust():
    doc = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()) / "share/doc/rust"
    page = (doc / "COPYRIGHT-library.html").read_text()
    # It repeats the same few texts for every crate: once is enough.
    texts = [html.unescape(t) for t in dict.fromkeys(re.findall(r"<pre>(.*?)</pre>", page, re.S))]
    rest = html.unescape(re.sub(r"<(style|script|pre)\b.*?</\1>|<[^>]*>", "", page, flags=re.S))
    add("The Rust standard library", "MIT OR Apache-2.0, and others", "https://github.com/rust-lang/rust", [re.sub(r"\n\s*\n+", "\n\n", rest), *texts])


def alpine(engine):
    """The packages in the engine, with the texts in their sources."""
    licenses = {}
    for db in ("installed", "installed.kernel"):
        for entry in (engine / db).read_text().split("\n\n"):
            f = dict(line.split(":", 1) for line in entry.splitlines() if line[1:2] == ":")
            if f and (db == "installed" or f["P"] == "linux-virt"):
                licenses.setdefault(f"{f['o']}-{f['c'][:12]}", {})[f"{f['P']} {f['V']}"] = f["L"]
    for dir, names in sorted(licenses.items()):
        texts = []
        for archive in sorted((engine / "sources" / dir).iterdir()):
            if not re.search(r"\.(tar\.\w+|tgz)$", archive.name):
                continue
            with tarfile.open(archive) as tar:
                for m in tar:
                    path = m.name.removeprefix("./").split("/")[1:]
                    # At the top, and the kernel's folder of them.
                    if m.isfile() and path and (len(path) == 1 and LICENSE.search(path[0]) or path[0] == "LICENSES"):
                        texts.append(tar.extractfile(m).read().decode(errors="replace"))
        add(", ".join(sorted(names)), "; ".join(sorted(set(names.values()))), f"forge-sources.tar, folder {dir}", texts)


def exe():
    add("WebView2Loader.dll", "BSD-3-Clause", "https://www.nuget.org/packages/Microsoft.Web.WebView2", [(UI / "licenses/WebView2Loader.txt").read_text()])
    for name, package in (("mingw-w64 runtime", "mingw-w64-x86-64-dev"), ("GCC runtime library", "gcc-mingw-w64-base")):
        text = Path(f"/usr/share/doc/{package}/copyright").read_text()
        add(name, "see the text", f"https://packages.debian.org/{package}", [text])
    alpine(UI / "windows/engine")


def main():
    args = sys.argv[1:]
    whole = "--exe" in args
    args = [a for a in args if a != "--exe"]
    for manifest, target in zip(args[::2], args[1::2], strict=True):
        crates(manifest, target)
    rust()
    if any("ui/" in a for a in args):
        add("xterm.js, @xterm/addon-fit", "MIT", "https://github.com/xtermjs/xterm.js", [(UI / "dist/vendor/LICENSE").read_text()])
    if whole:
        exe()
    if not args:
        sys.exit(__doc__)

    print("forge is licensed under the Apache License 2.0. It contains the software below, each under its own license.\n")
    if whole:
        print("The Linux engine in forge.exe (the kernel, BusyBox, nftables and others) consists of separate programs. Their\n"
              "complete source, with the recipes and patches they were built with, is in forge-sources.tar, which is offered\n"
              "at the place where you got forge.exe.\n")
    users = {}
    for name, license, source, texts in sorted(set((n, l, s, tuple(t)) for n, l, s, t in parts), key=lambda p: p[0].lower()):
        print(f"{name}\n    {license}\n    {source}")
        for t in texts:
            users.setdefault(t, []).append(name)
    for text, names in users.items():
        print(f"\n{'=' * 100}\n{', '.join(dict.fromkeys(names))}\n{'=' * 100}\n\n{text}")


main()
