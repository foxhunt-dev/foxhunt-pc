#!/usr/bin/env python3
"""Publish or update the Yellowstone Native PC Engineering Devlog on rentry.co.

Stores the live URL and secret edit code in `rentry_credentials.json` (git-ignored/local)
so subsequent runs update the existing page in place via rentry.co's official API.
"""
import json
import pathlib
import secrets
import sys
import urllib.error
import urllib.parse
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parent
MD_PATH = ROOT / "yellowstone-devlog.md"
CRED_PATH = ROOT / "rentry_credentials.json"
DEFAULT_SLUG = "yellowstone-gtavi"
USER_AGENT = "YellowstoneDevlog/1.0"


def post_form(url: str, data: dict[str, str], headers: dict[str, str] | None = None) -> tuple[int, str]:
    encoded = urllib.parse.urlencode(data).encode("utf-8")
    req = urllib.request.Request(url, data=encoded, method="POST")
    req.add_header("User-Agent", USER_AGENT)
    req.add_header("Referer", "https://rentry.co")
    if headers:
        for k, v in headers.items():
            req.add_header(k, v)
    try:
        with urllib.request.urlopen(req, timeout=20) as resp:
            return resp.status, resp.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", errors="replace")


def main() -> int:
    text = MD_PATH.read_text(encoding="utf-8")
    metadata = (
        "PAGE_TITLE = Yellowstone | Native PC Engineering Devlog & Roadmap\n"
        "SHARE_TITLE = Yellowstone Native PC Port Engineering Devlog\n"
        "SHARE_DESCRIPTION = Cleanroom native PC port engineering roadmap, benchmarks, and devlog (No Frame Gen).\n"
    )

    if CRED_PATH.exists():
        creds = json.loads(CRED_PATH.read_text(encoding="utf-8"))
        slug = creds["slug"]
        edit_code = creds["edit_code"]
        status, body = post_form(
            f"https://rentry.co/api/edit/{slug}",
            {"edit_code": edit_code, "text": text, "metadata": metadata},
        )
        print(f"EDIT status={status} body={body}")
        if status == 200:
            print(f"LIVE_URL=https://rentry.co/{slug}")
            return 0
        return 1

    # Create new page with a custom slug (fallback to suffixed slug if taken)
    edit_code = secrets.token_urlsafe(18)
    for slug in (DEFAULT_SLUG, f"{DEFAULT_SLUG}-{secrets.token_hex(2)}"):
        status, body = post_form(
            "https://rentry.co/api/new",
            {"url": slug, "edit_code": edit_code, "text": text, "metadata": metadata},
        )
        print(f"CREATE slug={slug} status={status} body={body}")
        if status == 200:
            try:
                parsed = json.loads(body)
            except json.JSONDecodeError:
                parsed = {}
            if str(parsed.get("status")) == "200" or parsed.get("url"):
                final_url = parsed.get("url") or f"https://rentry.co/{slug}"
                final_slug = final_url.rstrip("/").split("/")[-1]
                final_code = parsed.get("edit_code") or edit_code
                creds = {
                    "url": f"https://rentry.co/{final_slug}",
                    "slug": final_slug,
                    "edit_url": f"https://rentry.co/{final_slug}/edit",
                    "edit_code": final_code,
                }
                CRED_PATH.write_text(json.dumps(creds, indent=2) + "\n", encoding="utf-8")
                print(f"SAVED_CREDS={CRED_PATH}")
                print(f"LIVE_URL={creds['url']}")
                print(f"EDIT_URL={creds['edit_url']}")
                return 0
    return 1


if __name__ == "__main__":
    sys.exit(main())
