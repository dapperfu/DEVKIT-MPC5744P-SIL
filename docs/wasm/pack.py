#!/usr/bin/env python3
"""Pack the output of wasm-bindgen (--target no-modules) into one HTML file.

usage: pack.py TEMPLATE GLUE.js MODULE.wasm OUTPUT.html
"""
import base64
import gzip
import re
import sys
from pathlib import Path

template, glue, module, output = map(Path, sys.argv[1:])
script = glue.read_text(encoding="utf-8")
# The glue finds its module next to its own URL. Here it has none, and the page
# hands it the module; making the URL would fail where the page has no usual address.
own_url = "new URL(document.currentScript.src, location.href).toString()"
if script.count(own_url) != 1:
    sys.exit(f"{glue}: not as wasm-bindgen 0.2.129 writes it")
script = script.replace(own_url, "undefined")
# Inside <script>, these would end or confuse the element.
script = re.sub(r"<(?=/script|!--|script)", r"\\x3C", script, flags=re.IGNORECASE)
# No time stamp, so that the same build gives the same file.
wasm = base64.b64encode(gzip.compress(module.read_bytes(), 9, mtime=0)).decode()
page = template.read_text(encoding="utf-8")
parts = {"@WASM@": wasm, "@GLUE@": script}
for mark in parts:
    if page.count(mark) != 1:
        sys.exit(f"{template}: {mark} must occur once")
page = re.sub("|".join(parts), lambda m: parts[m[0]], page)
output.parent.mkdir(parents=True, exist_ok=True)
output.write_text(page, encoding="utf-8", newline="\n")
print(f"{output}: {output.stat().st_size / 1e6:.1f} MB")
