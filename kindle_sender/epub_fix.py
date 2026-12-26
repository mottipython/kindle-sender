"""Kindle EPUB fixes — Python port of innocenat/kindle-epub-fix.

Four fixes, all applied in-memory then repacked atomically:

  encoding   Kindle assumes latin-1 for XHTML with no XML declaration, which
             turns every non-ASCII character into mojibake. Prepend one.
  language   A missing/invalid <dc:language> makes the Kindle refuse the book
             or file it under the wrong dictionary.
  body-id    A hyperlink targeting an id that lives on <body> (common in TOCs)
             silently dead-ends on Kindle. The fragment is dropped so the link
             lands at the top of the file, which is the same place.
  stray img  <img> pointing at a file that isn't in the archive aborts the
             Kindle's renderer for the whole chapter.
"""

from __future__ import annotations

import codecs
import html
import os
import posixpath
import re
import shutil
import tempfile
import unicodedata
from urllib.parse import unquote
import zipfile

XHTML_EXT = (".xhtml", ".html", ".htm", ".xht")
MAX_UNPACKED_BYTES = 1024 * 1024 * 1024

# Matches an XML declaration at the very start of the document.
_XML_DECL = re.compile(r"^\s*<\?xml[^>]*\?>", re.IGNORECASE)
_XML_DECL_ENCODING = re.compile(r'encoding\s*=\s*["\'][^"\']*["\']', re.IGNORECASE)
_BODY_ID = re.compile(r"<body\b[^>]*\bid\s*=\s*[\"']([^\"']+)[\"']", re.IGNORECASE)
_HREF = re.compile(r"""(href\s*=\s*)(["'])([^"']+)(\2)""", re.IGNORECASE)
_IMG_OR_COMMENT = re.compile(
    r"""<!--.*?-->|<img\b(?:[^>"']|"[^"]*"|'[^']*')*>""", re.IGNORECASE | re.DOTALL
)
_IMG_SRC = re.compile(r"""(?:^|\s)src\s*=\s*(?:"([^"]*)"|'([^']*)')""", re.IGNORECASE)
_UNQUOTED_SRC = re.compile(r"""\ssrc\s*=\s*[^\s"'>]""", re.IGNORECASE)
_SCHEME = re.compile(r"[a-z][a-z0-9+.-]*:", re.IGNORECASE)
_DC_LANGUAGE = re.compile(
    r"<(dc:language|language)\b([^>]*)>(.*?)</\1>", re.IGNORECASE | re.DOTALL
)
_METADATA_OPEN = re.compile(r"<(\w*:?metadata)\b[^>]*>", re.IGNORECASE)
_LANG_CODE = re.compile(r"^[a-z]{2,3}(-[a-z0-9]{2,8})*$", re.IGNORECASE)
_BAD_LANGS = {"", "und", "unknown", "none", "null", "xx"}


class EpubFixError(Exception):
    pass


def _read_all(path):
    """Return (ordered names, {name: bytes}) for every entry in the epub."""
    with zipfile.ZipFile(path, "r") as zf:
        bad = zf.testzip()
        if bad is not None:
            raise EpubFixError(f"corrupt entry in archive: {bad}")
        names = zf.namelist()
        files = {}
        total = 0
        for n in names:
            remaining = MAX_UNPACKED_BYTES - total
            chunks = []
            entry_bytes = 0
            with zf.open(n, "r") as fp:
                while True:
                    chunk = fp.read(min(65536, remaining - entry_bytes + 1))
                    if not chunk:
                        break
                    entry_bytes += len(chunk)
                    if entry_bytes > remaining:
                        raise EpubFixError("unpacked EPUB exceeds maximum allowed size")
                    chunks.append(chunk)
            total += entry_bytes
            files[n] = b"".join(chunks)
        return names, files


_DECLARED_ENCODING = re.compile(
    rb"""<\?xml[^>]*\bencoding\s*=\s*["']([^"']+)["']|<meta\b[^>]*?\bcharset\s*=\s*["']?\s*([a-zA-Z0-9._-]+)""",
    re.IGNORECASE,
)


def _mostly_utf8(data):
    stray = []

    def _cp1252_byte(exc):
        stray.append(exc.start)
        return exc.object[exc.start : exc.start + 1].decode("cp1252", "replace"), exc.start + 1

    codecs.register_error("epub-stray-byte", _cp1252_byte)
    text = data.decode("utf-8-sig", "epub-stray-byte")
    non_ascii = sum(1 for ch in text if ch > "\x7f") - len(stray)
    return text if non_ascii > len(stray) else None


def _decode(data):
    if data.startswith((codecs.BOM_UTF16_LE, codecs.BOM_UTF16_BE)):
        return data.decode("utf-16", "replace").lstrip("\ufeff"), "utf-16"
    if data.startswith(b"<\0"):
        return data.decode("utf-16-le", "replace").lstrip("\ufeff"), "utf-16-le"
    if data.startswith(b"\0<"):
        return data.decode("utf-16-be", "replace").lstrip("\ufeff"), "utf-16-be"
    try:
        return data.decode("utf-8-sig").lstrip("\ufeff"), "utf-8"
    except UnicodeDecodeError:
        pass

    decl = _DECLARED_ENCODING.search(data)
    decl_enc = None
    if decl:
        enc_bytes = decl.group(1) or decl.group(2)
        enc_name = enc_bytes.decode("ascii", "ignore").strip()
        try:
            canonical = codecs.lookup(enc_name).name
            if not canonical.startswith(("utf-16", "utf-32")):
                decl_enc = canonical
        except LookupError:
            pass

    if decl_enc in (None, "utf-8"):
        text = _mostly_utf8(data)
        if text is not None:
            return text.lstrip("\ufeff"), "utf-8"

    for enc in filter(None, (decl_enc, "cp1252", "latin-1")):
        try:
            return data.decode(enc).lstrip("\ufeff"), enc
        except (UnicodeDecodeError, LookupError):
            continue
    return data.decode("latin-1", "replace").lstrip("\ufeff"), "latin-1"


def _encode_xml_utf8(text):
    decl = _XML_DECL.match(text)
    if decl and _XML_DECL_ENCODING.search(decl.group(0)):
        fixed = _XML_DECL_ENCODING.sub('encoding="utf-8"', decl.group(0), count=1)
        text = fixed + text[decl.end():]
    return text.encode("utf-8")


def _opf_path(files):
    """Locate the OPF via META-INF/container.xml, falling back to a scan."""
    container = files.get("META-INF/container.xml")
    if container:
        m = re.search(
            r"""full-path\s*=\s*["']([^"']+)["']""", container.decode("utf-8", "replace")
        )
        if m:
            return m.group(1)
    for name in files:
        if name.lower().endswith(".opf"):
            return name
    return None


def _fix_encoding(files, changes):
    for name in list(files):
        if not name.lower().endswith(XHTML_EXT):
            continue
        raw_text, enc = _decode(files[name])
        text = raw_text.lstrip("\ufeff")
        decl = _XML_DECL.match(text)
        if decl is None:
            files[name] = ('<?xml version="1.0" encoding="utf-8"?>\n' + text).encode("utf-8")
            changes.append(f"encoding: added XML declaration to {name}")
        elif not _XML_DECL_ENCODING.search(decl.group(0)):
            fixed = decl.group(0).rstrip()[:-2].rstrip() + ' encoding="utf-8"?>'
            files[name] = (fixed + text[decl.end():]).encode("utf-8")
            changes.append(f"encoding: added utf-8 to declaration in {name}")
        elif enc not in ("utf-8", "utf-8-sig"):
            fixed = _XML_DECL_ENCODING.sub('encoding="utf-8"', decl.group(0), count=1)
            files[name] = (fixed + text[decl.end():]).encode("utf-8")
            changes.append(f"encoding: normalized {enc} to utf-8 in {name}")
        else:
            enc_attr = _XML_DECL_ENCODING.search(decl.group(0))
            if enc_attr and "utf-8" not in enc_attr.group(0).lower():
                fixed = _XML_DECL_ENCODING.sub('encoding="utf-8"', decl.group(0), count=1)
                files[name] = (fixed + text[decl.end():]).encode("utf-8")
                changes.append(f"encoding: normalized declaration to utf-8 in {name}")


def _fix_language(files, changes, default_lang="en"):
    opf = _opf_path(files)
    if not opf or opf not in files:
        return
    text, _ = _decode(files[opf])
    m = _DC_LANGUAGE.search(text)
    if m:
        current = m.group(3).strip()
        if current.lower() in _BAD_LANGS or not _LANG_CODE.match(current):
            new = f"<{m.group(1)}{m.group(2)}>{default_lang}</{m.group(1)}>"
            text = text[: m.start()] + new + text[m.end():]
            files[opf] = _encode_xml_utf8(text)
            changes.append(f"language: {current!r} -> {default_lang!r}")
        return
    # No language element at all — insert one right after <metadata>.
    meta = _METADATA_OPEN.search(text)
    if meta:
        text = (
            text[: meta.end()]
            + f"\n    <dc:language>{default_lang}</dc:language>"
            + text[meta.end():]
        )
        files[opf] = _encode_xml_utf8(text)
        changes.append(f"language: missing -> {default_lang!r}")


def _same_file(name):
    return unicodedata.normalize("NFC", name.replace("\\", "/")).casefold()


def _candidate_paths(base, raw):
    unescaped = html.unescape(raw)
    candidates = []
    for link in (raw, unescaped, unquote(unescaped)):
        for variant in (link, re.split("[?#]", link)[0]):
            norm = posixpath.normpath(posixpath.join(base, variant.replace("\\", "/"))).lstrip("/")
            if norm not in candidates:
                candidates.append(norm)
    return candidates


def _fix_body_id_links(files, changes):
    # Collect every id that sits on a <body> tag, keyed by archive path.
    body_ids = {}
    folded = {_same_file(n): n for n in files}
    for name in files:
        if not name.lower().endswith(XHTML_EXT):
            continue
        text, _ = _decode(files[name])
        m = _BODY_ID.search(text)
        if m:
            body_ids[name] = m.group(1)
    if not body_ids:
        return

    for name in list(files):
        if not name.lower().endswith(XHTML_EXT):
            continue
        text, _ = _decode(files[name])
        base = posixpath.dirname(name)
        hits = []

        def repl(match):
            href = match.group(3)
            if "#" not in href or href.lower().startswith(("http:", "https:", "mailto:")):
                return match.group(0)
            target, _, frag = href.partition("#")
            if target:
                candidates = _candidate_paths(base, target)
                resolved = [folded.get(_same_file(c), c) for c in candidates]
                if not any(body_ids.get(c) == frag for c in resolved):
                    return match.group(0)
            elif body_ids.get(name) != frag:
                return match.group(0)
            hits.append(href)
            return f"{match.group(1)}{match.group(2)}{target or ''}{match.group(4)}"

        new_text = _HREF.sub(repl, text)
        if hits:
            files[name] = _encode_xml_utf8(new_text)
            changes.append(f"body-id: stripped {len(hits)} link fragment(s) in {name}")


def _fix_stray_images(files, changes):
    present = set(files)
    folded = {_same_file(n) for n in files}
    for name in list(files):
        if not name.lower().endswith(XHTML_EXT):
            continue
        text, _ = _decode(files[name])
        base = posixpath.dirname(name)
        removed = []

        def repl(match):
            tag = match.group(0)
            if tag.startswith("<!--"):
                return tag
            src_match = _IMG_SRC.search(tag)
            src = (src_match.group(1) or src_match.group(2) or "").strip() if src_match else ""
            if _SCHEME.match(src) or (not src_match and _UNQUOTED_SRC.search(tag)):
                return tag
            if src:
                for c in _candidate_paths(base, src):
                    if c in present or _same_file(c) in folded:
                        return tag
            removed.append(src)
            return ""

        new_text = _IMG_OR_COMMENT.sub(repl, text)
        if removed:
            files[name] = _encode_xml_utf8(new_text)
            changes.append(f"stray-img: removed {len(removed)} broken <img> in {name}")


def _repack(src_path, names, files, dest_path):
    """Write a spec-compliant epub: mimetype first and stored, rest deflated."""
    order = [n for n in names if n in files]
    order += [n for n in files if n not in names]
    if "mimetype" in order:
        order.remove("mimetype")
    order.insert(0, "mimetype")
    if "mimetype" not in files:
        files["mimetype"] = b"application/epub+zip"

    with zipfile.ZipFile(dest_path, "w") as zf:
        zf.writestr(
            zipfile.ZipInfo("mimetype"), files["mimetype"], compress_type=zipfile.ZIP_STORED
        )
        for name in order[1:]:
            zf.writestr(name, files[name], compress_type=zipfile.ZIP_DEFLATED)


def _validate(path):
    with zipfile.ZipFile(path, "r") as zf:
        if zf.testzip() is not None:
            raise EpubFixError("repacked archive failed CRC check")
        names = zf.namelist()
        if not names or names[0] != "mimetype":
            raise EpubFixError("mimetype is not the first entry")
        if zf.read("mimetype").strip() != b"application/epub+zip":
            raise EpubFixError("mimetype content is wrong")
        if "META-INF/container.xml" not in names:
            raise EpubFixError("META-INF/container.xml missing")
        opf = _opf_path({n: zf.read(n) for n in ("META-INF/container.xml",)})
        if opf and opf not in names:
            raise EpubFixError(f"OPF {opf} referenced but missing")


def fix_epub(path, in_place=True, dest=None, default_lang="en"):
    """Apply all Kindle fixes to `path`.

    Returns a list of human-readable change descriptions (empty = nothing to do).
    The original is only replaced once the rewritten file validates.
    """
    if not zipfile.is_zipfile(path):
        raise EpubFixError("not a zip archive — is this really an epub?")

    names, files = _read_all(path)
    changes = []
    _fix_encoding(files, changes)
    _fix_language(files, changes, default_lang)
    _fix_body_id_links(files, changes)
    _fix_stray_images(files, changes)

    target = dest or path
    if not changes and in_place and target == path:
        return changes

    tmp_dir = os.path.dirname(os.path.abspath(target)) or "."
    fd, tmp = tempfile.mkstemp(suffix=".epub", dir=tmp_dir)
    os.close(fd)
    try:
        _repack(path, names, files, tmp)
        _validate(tmp)
        shutil.move(tmp, target)
    except Exception:
        if os.path.exists(tmp):
            os.unlink(tmp)
        raise
    return changes
