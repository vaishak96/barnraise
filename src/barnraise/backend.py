"""Talk to the local inference backend: Ollama (/api/tags, /api/ps) or llama.cpp llama-server."""

from __future__ import annotations

import http.client
import json

from .util import split_url


class Backend:
    def __init__(self, url: str, kind: str = "auto", api_key: str | None = None):
        self.url, self.kind, self.api_key = url.rstrip("/"), kind, api_key
        self.host, self.port = split_url(self.url)

    def connect(self, timeout: float = 5.0) -> http.client.HTTPConnection:
        return http.client.HTTPConnection(self.host, self.port, timeout=timeout)

    def headers(self) -> dict:
        h = {"Content-Type": "application/json"}
        if self.api_key:
            h["Authorization"] = f"Bearer {self.api_key}"
        return h

    def get_json(self, path: str, timeout: float = 3.0):
        c = self.connect(timeout)
        try:
            c.request("GET", path, headers=self.headers())
            r = c.getresponse()
            if r.status != 200:
                return None
            return json.loads(r.read())
        except (OSError, ValueError, http.client.HTTPException):
            return None
        finally:
            c.close()

    def detect(self) -> str:
        if self.kind != "auto":
            return self.kind
        self.kind = "ollama" if self.get_json("/api/tags") is not None else "llamacpp"
        return self.kind

    def models(self) -> list[str] | None:
        """Installed model names, or None when the backend is unreachable."""
        if self.detect() == "ollama":
            d = self.get_json("/api/tags")
            return None if d is None else [m["name"] for m in d.get("models", []) if "name" in m]
        d = self.get_json("/v1/models")
        return None if d is None else [m["id"] for m in d.get("data", []) if "id" in m]

    def loaded(self, installed: list[str]) -> list[str]:
        """Models already in memory. llama-server serves one model, always loaded."""
        if self.detect() == "ollama":
            d = self.get_json("/api/ps") or {}
            return [m["name"] for m in d.get("models", []) if "name" in m]
        return list(installed)
