"""Which spoken `open` names are links. No DNS, network calls or application lookup."""

from __future__ import annotations

import re

from .tlds import TLDS

SCHEME = re.compile(r"^[a-zA-Z][a-zA-Z0-9+.-]*:")
# Never infer a web address from an absolute path or an application suffix.
_DOMAIN = re.compile(r"(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}", re.I | re.ASCII)


def instant_link(name: str) -> str | None:
    """An explicit scheme is a link as it stands.

    A bare name becomes an https link only when it parses as a host whose
    top-level domain is real (IANA root zone): "budget.csv" or "Notes" stay
    names for the client to resolve as an app or folder.
    """
    host = re.split(r"[/#?]", name, maxsplit=1)[0]
    domain, _, port = host.partition(":")
    # Preserve bundle identifiers and common local names such as Notes.app.
    local = domain.lower().startswith(("com.", "org.", "net.", "io.")) and domain.count(".") >= 2
    local |= domain.lower().endswith((".app", ".exe", ".txt", ".md", ".pdf", ".docx", ".xlsx"))
    real = domain.rpartition(".")[2].lower() in TLDS
    if not local and real and _DOMAIN.fullmatch(domain) and (not port or port.isdecimal()):
        return "https://" + name
    if SCHEME.match(name):
        return name
    return None
