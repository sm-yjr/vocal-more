"""Small GitHub API adapter; authentication remains owned by gh.

Uses a stdlib HTTPS keep-alive connection pool for low-latency REST calls and
direct streaming uploads to uploads.github.com, while transparently falling
back to the ``gh`` CLI when proxy environment variables are configured or no
token can be resolved directly.
"""

from __future__ import annotations

import http.client
import json
import os
import re
import ssl
import subprocess
import threading
from pathlib import Path
from urllib.parse import quote, urlsplit

from .model import REPOSITORY, ReleaseError, file_hash, sha256

_PROXY_ENV_VARS = ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy")
_SSL_CONTEXT = ssl.create_default_context()
_MAX_REDIRECTS = 5
_UPLOAD_CHUNK_BYTES = 256 * 1024


class APIError(ReleaseError):
    def __init__(self, message: str, status: int = 0):
        super().__init__(message)
        self.status = status


def _has_proxy_env() -> bool:
    return any(os.environ.get(name) for name in _PROXY_ENV_VARS)


class _HTTPSPool:
    """Thread-local keep-alive HTTPSConnection pool using only the Python stdlib."""

    def __init__(self, timeout: float = 60.0):
        self._timeout = timeout
        self._local = threading.local()

    def _conns(self) -> dict[tuple[str, int], http.client.HTTPSConnection]:
        conns = getattr(self._local, "conns", None)
        if conns is None:
            conns = {}
            self._local.conns = conns
        return conns

    def _get_conn(self, host: str, port: int) -> http.client.HTTPSConnection:
        conns = self._conns()
        key = (host, port)
        conn = conns.get(key)
        if conn is None:
            conn = http.client.HTTPSConnection(host, port, timeout=self._timeout, context=_SSL_CONTEXT)
            conns[key] = conn
        return conn

    def _drop_conn(self, host: str, port: int) -> None:
        conn = self._conns().pop((host, port), None)
        if conn is not None:
            try:
                conn.close()
            except Exception:
                pass

    def request(
        self,
        method: str,
        url: str,
        *,
        headers: dict[str, str] | None = None,
        body: bytes | None = None,
        file_path: Path | None = None,
        timeout: float | None = None,
    ) -> tuple[int, dict[str, str], bytes]:
        current_url = url
        current_headers = dict(headers or {})
        origin_host = urlsplit(url).hostname

        for _ in range(_MAX_REDIRECTS + 1):
            parts = urlsplit(current_url)
            if parts.scheme != "https" or not parts.hostname:
                raise ReleaseError(f"Unsupported URL for HTTPS pool: {current_url}")
            host = parts.hostname
            port = parts.port or 443
            target = parts.path or "/"
            if parts.query:
                target = f"{target}?{parts.query}"

            # Drop Authorization header when redirected to a different host (e.g., S3/Azure asset storage).
            req_headers = dict(current_headers)
            if host != origin_host:
                for key in list(req_headers):
                    if key.lower() == "authorization":
                        req_headers.pop(key, None)
            req_headers.setdefault("Connection", "keep-alive")

            status, resp_headers, payload = self._send_once(
                host,
                port,
                method,
                target,
                req_headers,
                body=body,
                file_path=file_path,
                timeout=timeout,
            )
            if status in (301, 302, 303, 307, 308):
                location = resp_headers.get("location")
                if not location:
                    return status, resp_headers, payload
                if location.startswith("/"):
                    location = f"https://{host}{location}"
                current_url = location
                if status == 303 or (status in (301, 302) and method not in ("GET", "HEAD")):
                    method = "GET"
                    body = None
                    file_path = None
                continue
            return status, resp_headers, payload
        raise ReleaseError(f"Too many redirects fetching {url}")

    def _send_once(
        self,
        host: str,
        port: int,
        method: str,
        target: str,
        headers: dict[str, str],
        *,
        body: bytes | None = None,
        file_path: Path | None = None,
        timeout: float | None = None,
    ) -> tuple[int, dict[str, str], bytes]:
        # Retry once on a stale pooled keep-alive connection for idempotent reads or before upload body commit.
        max_attempts = 2 if file_path is None else 2
        for attempt in range(max_attempts):
            conn = self._get_conn(host, port)
            if timeout is not None and conn.sock is not None:
                conn.sock.settimeout(timeout)
            try:
                if file_path is not None:
                    size = file_path.stat().st_size
                    conn.putrequest(method, target)
                    for key, value in headers.items():
                        conn.putheader(key, value)
                    if not any(k.lower() == "content-length" for k in headers):
                        conn.putheader("Content-Length", str(size))
                    conn.endheaders()
                    with file_path.open("rb") as source:
                        while True:
                            chunk = source.read(_UPLOAD_CHUNK_BYTES)
                            if not chunk:
                                break
                            conn.send(chunk)
                else:
                    conn.request(method, target, body=body, headers=headers)
                response = conn.getresponse()
                payload = response.read()
                resp_headers = {k.lower(): v for k, v in response.getheaders()}
                if resp_headers.get("connection", "").lower() == "close":
                    self._drop_conn(host, port)
                return response.status, resp_headers, payload
            except (
                http.client.RemoteDisconnected,
                http.client.BadStatusLine,
                http.client.CannotSendRequest,
                BrokenPipeError,
                ConnectionResetError,
            ):
                self._drop_conn(host, port)
                if attempt + 1 >= max_attempts or file_path is not None and attempt > 0:
                    raise
            except Exception:
                self._drop_conn(host, port)
                raise
        raise ReleaseError(f"HTTPS request failed for {host}{target}")


_PUBLIC_POOL = _HTTPSPool(timeout=15.0)


def pooled_get(url: str, *, headers: dict[str, str] | None = None, timeout: float = 10.0) -> tuple[int, bytes] | None:
    """Perform a keep-alive HTTPS GET when no proxy env is active; returns None to let caller fall back."""
    if _has_proxy_env() or not url.startswith("https://"):
        return None
    status, _, payload = _PUBLIC_POOL.request("GET", url, headers=headers, timeout=timeout)
    return status, payload


class GitHub:
    def __init__(self, repository: str = REPOSITORY, *, use_http: bool = False):
        self.repository = repository
        self._pool = _HTTPSPool(timeout=120.0)
        self._token_lock = threading.Lock()
        self._token: str | None = None
        self._token_checked = False
        self._use_http = use_http and not _has_proxy_env()

    def enable_http_pool(self) -> None:
        if type(self) is GitHub and not _has_proxy_env():
            self._use_http = True

    def _resolve_token(self) -> str | None:
        if not self._use_http:
            return None
        if self._token_checked:
            return self._token
        with self._token_lock:
            if self._token_checked:
                return self._token
            token = os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN") or ""
            if not token:
                result = subprocess.run(["gh", "auth", "token"], capture_output=True, text=True, check=False)
                if result.returncode == 0:
                    token = result.stdout.strip()
            self._token = token or None
            self._token_checked = True
            return self._token

    def _api_via_http(self, path: str, *, method: str = "GET", data=None, binary: bool = False):
        token = self._resolve_token()
        if not token:
            return None, False
        url = path if path.startswith("https://") else f"https://api.github.com/repos/{self.repository}/{path}"
        headers = {
            "Authorization": f"Bearer {token}",
            "User-Agent": "vocal-more-release",
            "X-GitHub-Api-Version": "2022-11-28",
        }
        # Release assets require octet-stream to select the file. Actions ZIP
        # downloads instead require the default JSON Accept header, then redirect
        # to archive storage; `binary` only controls decoding of that response.
        if binary and re.fullmatch(r"releases/assets/\d+", path):
            headers["Accept"] = "application/octet-stream"
        else:
            headers["Accept"] = "application/vnd.github+json"
        body = None
        if data is not None:
            body = json.dumps(data).encode()
            headers["Content-Type"] = "application/json"
        try:
            status, _, payload = self._pool.request(method, url, headers=headers, body=body)
        except OSError as exc:
            raise APIError(f"GitHub {method} {path}: {exc}", 0) from exc
        if status >= 400:
            detail = payload.decode(errors="replace").strip()
            raise APIError(f"GitHub {method} {path}: HTTP {status} {detail}", status)
        if binary:
            return payload, True
        return (json.loads(payload) if payload.strip() else None), True

    def api(self, path: str, *, method: str = "GET", data=None, binary: bool = False):
        if self._use_http:
            result, handled = self._api_via_http(path, method=method, data=data, binary=binary)
            if handled:
                return result
        endpoint = path if path.startswith("https://") else f"repos/{self.repository}/{path}"
        command = ["gh", "api", endpoint, "--method", method]
        # Release assets require octet-stream to select the file. Actions ZIP
        # downloads instead require the default JSON Accept header, then redirect
        # to archive storage; `binary` only controls decoding of that response.
        if binary and re.fullmatch(r"releases/assets/\d+", path):
            command += ["-H", "Accept: application/octet-stream"]
        body = None
        if data is not None:
            command += ["--input", "-"]
            body = json.dumps(data).encode()
        result = subprocess.run(command, input=body, capture_output=True, check=False)
        if result.returncode:
            error = result.stderr.decode(errors="replace")
            match = re.search(r"HTTP (\d+)", error)
            raise APIError(f"GitHub {method} {path}: {error.strip()}", int(match[1]) if match else 0)
        if binary:
            return result.stdout
        return json.loads(result.stdout) if result.stdout.strip() else None

    def optional(self, path: str):
        try:
            return self.api(path)
        except APIError as exc:
            if exc.status == 404:
                return None
            raise

    def pages(self, path: str, key: str | None = None) -> list:
        items = []
        separator = "&" if "?" in path else "?"
        for page in range(1, 101):
            response = self.api(f"{path}{separator}per_page=100&page={page}")
            batch = response[key] if key else response
            items.extend(batch)
            if len(batch) < 100:
                return items
        raise ReleaseError("GitHub pagination exceeded supported limit")

    def release(self, tag: str, *, include_drafts: bool = True):
        release = self.optional("releases/tags/" + quote(tag, safe=""))
        if release is not None or not include_drafts:
            return release
        # The tag endpoint only returns published releases. Drafts are visible
        # to the authenticated publisher in the release listing instead.
        drafts = [item for item in self.pages("releases")
                  if item.get("draft") and item.get("tag_name") == tag]
        if len(drafts) > 1:
            raise ReleaseError(f"Multiple draft releases for tag: {tag}")
        return drafts[0] if drafts else None

    def release_by_id(self, release_id: int, tag: str | None = None):
        """Fetch a known release directly by numeric ID without a 404+list scan."""
        if type(self) is GitHub:
            return self.optional(f"releases/{release_id}")
        # Subclasses (such as offline test fakes) may only implement tag/pages lookups.
        if tag is not None:
            return self.release(tag)
        return self.optional(f"releases/{release_id}")

    def tag_sha(self, tag: str) -> str:
        obj = self.api("git/ref/tags/" + quote(tag, safe=""))["object"]
        for _ in range(10):
            if obj["type"] == "commit":
                return obj["sha"]
            if obj["type"] != "tag":
                break
            obj = self.api(f"git/tags/{obj['sha']}")["object"]
        raise ReleaseError("Tag does not resolve to a commit")

    def asset_bytes(self, asset: dict) -> bytes:
        data = self.api(f"releases/assets/{asset['id']}", binary=True)
        digest = asset.get("digest")
        if len(data) != asset["size"] or (digest and digest != "sha256:" + sha256(data)):
            raise ReleaseError(f"Release asset digest mismatch: {asset['name']}")
        return data

    def verify_asset(self, asset: dict, path: Path) -> None:
        if asset.get("state") != "uploaded" or asset["size"] != path.stat().st_size:
            raise ReleaseError(f"Remote asset incomplete: {path.name}")
        digest = asset.get("digest")
        actual = digest.removeprefix("sha256:") if digest else sha256(self.asset_bytes(asset))
        if actual != file_hash(path):
            raise ReleaseError(f"Remote asset conflict: {path.name}")

    def upload_to_release(self, release_id: int | None, tag: str, path: Path) -> dict | None:
        """Stream an asset directly to uploads.github.com over the keep-alive pool.

        Subclasses (like FakeGitHub) keep using upload(tag, path) so existing
        contract tests exercise the exact same injection seams.
        """
        if type(self) is not GitHub or release_id is None:
            self.upload(tag, path)
            return None
        token = self._resolve_token()
        if not token:
            self.upload(tag, path)
            return None
        url = f"https://uploads.github.com/repos/{self.repository}/releases/{release_id}/assets?name={quote(path.name, safe='')}"
        headers = {
            "Authorization": f"Bearer {token}",
            "Accept": "application/vnd.github+json",
            "Content-Type": "application/octet-stream",
            "User-Agent": "vocal-more-release",
            "X-GitHub-Api-Version": "2022-11-28",
        }
        try:
            status, _, payload = self._pool.request("POST", url, headers=headers, file_path=path, timeout=300.0)
        except OSError as exc:
            raise APIError(f"GitHub upload {path.name}: {exc}", 0) from exc
        if status >= 400:
            detail = payload.decode(errors="replace").strip()
            raise APIError(f"GitHub upload {path.name}: HTTP {status} {detail}", status)
        return json.loads(payload) if payload.strip() else None

    def upload(self, tag: str, path: Path) -> None:
        # Deliberately no --clobber: retry decisions are made from remote hashes.
        if type(self) is GitHub and self._resolve_token():
            release = self.release(tag)
            if release is None:
                raise ReleaseError(f"Release not found for upload: {tag}")
            self.upload_to_release(release["id"], tag, path)
            return
        subprocess.run(["gh", "release", "upload", tag, str(path), "--repo", self.repository], check=True)


def named_asset(release: dict | None, name: str) -> dict | None:
    matches = [a for a in (release or {}).get("assets", []) if a["name"] == name]
    if len(matches) > 1:
        raise ReleaseError(f"Duplicate release asset: {name}")
    return matches[0] if matches else None
