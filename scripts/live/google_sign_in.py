"""The access token of a live test at Google: from a stored refresh token, or from the owner's
consent in the browser. Nothing it receives is written to a file or printed."""

import base64
import hashlib
import json
import secrets
import urllib.error
import urllib.parse
import urllib.request
import webbrowser
from typing import Any

AUTH = "https://accounts.google.com/o/oauth2/v2/auth"
TOKEN = "https://oauth2.googleapis.com/token"
# Writes only to calendars this client created; reads whose the token is and the calendar list.
SCOPES = ["https://www.googleapis.com/auth/calendar.app.created",
          "https://www.googleapis.com/auth/calendar.readonly"]


class Abort(Exception):
    """The run cannot go on; cleanup still happens."""


class NoRedirect(urllib.request.HTTPRedirectHandler):
    """A redirect would carry the credentials to a host nobody checked: it is an answer, not a hop."""

    def redirect_request(self, *_: Any, **__: Any) -> None:
        return None


OPENER = urllib.request.build_opener(NoRedirect)


def access_token(cfg: dict[str, str], account: str) -> str:
    """A token for `account`; whose it really is, the caller still asks the provider."""
    client = {"client_id": cfg["client_id"], "client_secret": cfg["client_secret"]}
    if "refresh_token" in cfg:
        return str(redeem(cfg, {**client, "grant_type": "refresh_token",
                                "refresh_token": cfg["refresh_token"]})["access_token"])
    if "public_url" not in cfg:
        raise Abort("the configuration has neither google.refresh_token nor public_url")
    redirect = cfg["public_url"].rstrip("/") + "/v1/oauth/google/callback"
    code, verifier = consent(cfg, account, redirect)
    grant = redeem(cfg, {**client, "grant_type": "authorization_code", "code": code,
                         "redirect_uri": redirect, "code_verifier": verifier})
    missing = set(SCOPES) - set(grant.get("scope", "").split())
    if missing:
        raise Abort(f"not every permission was ticked on Google's page: {sorted(missing)}")
    return str(grant["access_token"])


def consent(cfg: dict[str, str], account: str, redirect: str) -> tuple[str, str]:
    """Opens Google's consent page and takes the address it ends on; the code and its verifier.

    The client's one registered redirect is the address of a node that need not run, so the owner
    copies that address from the browser. No refresh token is asked for: the grant ends within
    an hour."""
    verifier, state = secrets.token_urlsafe(64), secrets.token_urlsafe(16)
    challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).rstrip(b"=").decode()
    url = cfg.get("auth_uri", AUTH) + "?" + urllib.parse.urlencode({
        "client_id": cfg["client_id"], "redirect_uri": redirect, "response_type": "code",
        "scope": " ".join(SCOPES), "access_type": "online", "prompt": "consent", "login_hint": account,
        "state": state, "code_challenge": challenge, "code_challenge_method": "S256"})
    print(f"1. Google's page opens in the browser. Sign in as {account}, no other account, and tick "
          f"every permission.\n   If it does not open, open this address:\n\n{url}\n")
    webbrowser.open(url)
    print(f"2. The browser ends on {urllib.parse.urlsplit(redirect).hostname}; an error page there is fine.")
    try:
        pasted = input("   Copy the whole address from the address bar, paste it here and press Enter:\n")
    except EOFError as e:
        raise Abort("no address was pasted") from e
    back = urllib.parse.parse_qs(urllib.parse.urlsplit(pasted.strip()).query)
    if back.get("state") != [state] or "code" not in back:
        raise Abort(f"the pasted address has no code for this request ({back.get('error', ['wrong address'])[0]})")
    return back["code"][0], verifier


def redeem(cfg: dict[str, str], form: dict[str, str]) -> dict[str, Any]:
    req = urllib.request.Request(cfg.get("token_uri", TOKEN), data=urllib.parse.urlencode(form).encode(),
                                 method="POST")
    try:
        with OPENER.open(req, timeout=60) as r:
            grant: dict[str, Any] = json.load(r)
            return grant
    except urllib.error.HTTPError as e:
        raise Abort(f"Google gave no token: {e.code} {e.read()[:200]!r}") from e
