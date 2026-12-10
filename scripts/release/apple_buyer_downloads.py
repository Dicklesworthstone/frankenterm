"""Check the Mac downloads embedded in the signed iPhone app."""
import os
from pathlib import Path
import plistlib
import sys
from urllib.parse import quote, urlsplit
from urllib.request import Request, urlopen
import zipfile


ARCHIVED_EXPORTER = "FrankenTermExport.app.zip"
EXPORTER = "FrankenTerm-Mac-Exporter.zip"
DESKTOP = "FrankenTerm-full-Mac.zip"
REPOSITORY = "Dicklesworthstone/frankenterm"


def paired_url(ref, filename=EXPORTER):
    return f"https://github.com/{REPOSITORY}/releases/download/{quote(ref, safe='')}/{filename}"


def verify(exporter_url, desktop_url, ref, version, build, paired_archive=None, desktop_archive=None):
    if exporter_url == desktop_url:
        raise ValueError("The two Mac download links must identify different apps")
    if desktop_archive is not None and desktop_url != paired_url(ref, DESKTOP):
        raise ValueError("The iPhone must link to the desktop ZIP tested with this release")
    for url, suffixes in ((exporter_url, (".dmg", ".zip")), (desktop_url, (".tar.xz", ".dmg", ".zip"))):
        parts = urlsplit(url)
        path = parts.path.split("/")
        if (parts.scheme != "https" or parts.netloc != "github.com" or parts.query or parts.fragment
                or len(path) != 7 or path[:5] != ["", *REPOSITORY.split("/"), "releases", "download"]
                or path[5] in ("", ".", "..", "latest") or not path[6].endswith(suffixes)):
            raise ValueError(f"Expected a pinned FrankenTerm Mac release asset: {url}")
        if paired_archive is not None and url == exporter_url == paired_url(ref):
            # The enclosing native build has signed, notarized, extracted and verified this ZIP.
            # DSR publishes these same bytes under the filename embedded in the iPhone app.
            if paired_archive.name != EXPORTER:
                raise ValueError("Paired exporter filename differs from its download URL")
            with zipfile.ZipFile(paired_archive) as archive:
                info = plistlib.loads(archive.read("FrankenTermExport.app/Contents/Info.plist"))
            if (info.get("CFBundleIdentifier"), info.get("CFBundleShortVersionString"), info.get("CFBundleVersion")) != (
                    "org.frankenterm.offline-export", version, build):
                raise ValueError("Paired Mac exporter does not match the iPhone release")
        elif desktop_archive is not None and url == desktop_url:
            if desktop_archive.name != DESKTOP:
                raise ValueError("Paired desktop filename differs from its download URL")
            with zipfile.ZipFile(desktop_archive) as archive:
                info = plistlib.loads(archive.read("FrankenTerm.app/Contents/Info.plist"))
            if info.get("CFBundleIdentifier") != "com.dicklesworthstone.frankenterm":
                raise ValueError("Paired desktop download must be the full Mac terminal")
        else:
            request = Request(url, method="HEAD", headers={"User-Agent": "FrankenTerm-release"})
            with urlopen(request, timeout=30) as response:
                if response.status != 200:
                    raise ValueError(f"Mac download is unavailable: {url}")


if __name__ == "__main__":
    if len(sys.argv) > 3:
        raise SystemExit("Expected the verified exporter ZIP and optional full Mac ZIP")
    verify(os.environ["FT_INCLUDED_MAC_DOWNLOAD_URL"], os.environ["FT_FULL_MAC_DOWNLOAD_URL"],
           os.environ["DSR_RELEASE_GIT_REF"], os.environ["FT_IOS_VERSION"], os.environ["FT_IOS_BUILD"],
           *map(Path, sys.argv[1:]))
