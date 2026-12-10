"""DSR native build of the distribution IPA and the notarized Mac exporter."""
import hashlib
import json
import os
from pathlib import Path
import plistlib
import runpy
import shutil
import subprocess
import sys
import tempfile
from apple_buyer_downloads import ARCHIVED_EXPORTER, DESKTOP, EXPORTER


def digest(path):
    with path.open("rb") as stream:
        checksum = hashlib.sha256()
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            checksum.update(chunk)
    return checksum.hexdigest()


def verify_mobile_attach(ios, desktop_app):
    # Exercise the Mac slice of the exact XCFramework built for the IPA.
    # A successful Swift invocation can also mean the filter matched zero tests.
    package = ios / "source/apps/apple/FrankenTermTerminal"
    with tempfile.TemporaryDirectory(prefix="ft-pair-", dir="/private/tmp") as directory:
        env = dict(os.environ, FT_PAIRED_DESKTOP_APP=str(desktop_app), FT_PAIRED_DESKTOP_TEST_DIR=directory)
        subprocess.run(["swift", "test", "--package-path", package, "--scratch-path", ios / "pair-test",
                        "--jobs", "2", "--disable-automatic-resolution",
                        "--filter", "PairedDesktopTests/testAttachToBundledDesktop"],
                       env=env, check=True, timeout=600)
        if not (Path(directory) / "received").is_file():
            raise ValueError("Missing proof that the mobile client read the packaged Mac pane")


def main():
    root = Path(__file__).resolve().parents[2]
    if root != Path.cwd().resolve() or (root / ".git").exists():
        raise SystemExit("Run from the DSR native source export")
    scratch = Path(sys.argv[1]).resolve()
    if scratch.is_relative_to(root):
        raise SystemExit("Use a build volume outside the DSR source export")
    scratch.mkdir(parents=True, exist_ok=True)
    out = Path(tempfile.mkdtemp(prefix="frankenterm-apple-", dir=scratch))
    print(f"Apple build outputs: {out}", flush=True)
    os.environ["CARGO_TARGET_DIR"] = str(out)
    scripts = root / "scripts"
    ios = out / f"appstore-ios-{os.environ['FT_IOS_VERSION']}-{os.environ['FT_IOS_BUILD']}"
    # Cargo and Xcode produce the export helper and app from this same source revision.
    helper_env = dict(os.environ, MACOSX_DEPLOYMENT_TARGET="14.0", RCH_CARGO_WRAPPER_BYPASS="1")
    subprocess.run(["cargo", "build", "--locked", "--release", "-j", "2", "-p", "frankenterm-machines",
                    "--target", "aarch64-apple-darwin"], check=True, env=helper_env)
    helper = out / "aarch64-apple-darwin/release/frankenterm-machines"
    buyer = runpy.run_path(str(scripts / "package-mac-buyer-download.py"))
    mac = out / "exporter"
    mac.mkdir()
    app = buyer["build_export"](root, mac, helper, version=os.environ["FT_IOS_VERSION"],
                                build=os.environ["FT_IOS_BUILD"])
    subprocess.run([sys.executable, scripts / "sign-macos-bundle.py", app,
                    os.environ["FT_MAC_DEVELOPER_ID"], "--notarize"], check=True)
    team = os.environ["FT_APPLE_TEAM_ID"]
    exporter = out / EXPORTER
    buyer["write_export_archive"](app, exporter)
    unpacked = mac / "unpacked"
    subprocess.run(["ditto", "-x", "-k", exporter, unpacked], check=True)
    buyer["verify_app"](unpacked / app.name, "org.frankenterm.offline-export", team)
    # DSR collects bundle members and standalone downloads in a single directory.
    # Both names refer to the same signed ZIP, including its stapled ticket.
    archived_exporter = out / ARCHIVED_EXPORTER
    os.link(exporter, archived_exporter)
    downloads = [exporter]
    desktop_input = None
    if desktop_source := os.environ.get("FT_PAIRED_DESKTOP_ARCHIVE"):
        desktop = out / DESKTOP
        shutil.copyfile(desktop_source, desktop)
        checksum = digest(desktop)
        if checksum != os.environ["FT_PAIRED_DESKTOP_SHA256"]:
            raise ValueError("Full Mac download differs from the qualified ZIP")
        desktop_dir = out / "qualified-desktop"
        subprocess.run(["ditto", "-x", "-k", desktop, desktop_dir], check=True)
        desktop_app = desktop_dir / "FrankenTerm.app"
        if set(desktop_dir.iterdir()) != {desktop_app}:
            raise ValueError("Full Mac ZIP must open as one FrankenTerm.app")
        buyer["verify_app"](desktop_app, "com.dicklesworthstone.frankenterm", team)
        with (desktop_app / "Contents/Info.plist").open("rb") as stream:
            info = plistlib.load(stream)
        desktop_input = {"name": desktop.name, "sha256": checksum, "bytes": desktop.stat().st_size,
                         "bundle_id": info["CFBundleIdentifier"], "version": info["CFBundleShortVersionString"],
                         "build": info["CFBundleVersion"]}
        downloads.append(desktop)
    subprocess.run(["/bin/bash", scripts / "package-ios-appstore.sh", *downloads], check=True)
    if desktop_input is not None:
        verify_mobile_attach(ios, desktop_app)
    archive = out / "FrankenTerm.xcarchive.zip"
    subprocess.run(["ditto", "-c", "-k", "--keepParent", ios / "FrankenTerm.xcarchive", archive], check=True)
    sbom = out / "apple.cdx.json"
    subprocess.run(["syft", "scan", "dir:" + str(root), "-o", "cyclonedx-json=" + str(sbom)], check=True)
    files = [ios / "export/FrankenTerm.ipa", archive, archived_exporter, ios / "native-library-inputs.json",
             sbom, app / "Contents/MacOS/frankenterm-machines"]
    provenance = out / "apple-release.json"
    with (ios / "FrankenTerm.xcarchive/Products/Applications/FrankenTerm.app/Info.plist").open("rb") as stream:
        ios_info = plistlib.load(stream)
    tools = {"xcode": ["xcodebuild", "-version"], "ios_sdk": ["xcrun", "--sdk", "iphoneos", "--show-sdk-version"],
             "mac_sdk": ["xcrun", "--sdk", "macosx", "--show-sdk-version"], "rust": ["rustc", "-vV"],
             "swift": ["swift", "--version"]}
    with provenance.open("x") as stream:
        json.dump({"source_revision": os.environ["DSR_RELEASE_GIT_SHA"], "source_ref": os.environ["DSR_RELEASE_GIT_REF"],
                   "ios_version": os.environ["FT_IOS_VERSION"], "ios_build": os.environ["FT_IOS_BUILD"],
                   "team": team, "buyer_url": ios_info["FTIncludedMacDownloadURL"],
                   "desktop_url": ios_info["FTFullMacDownloadURL"], "independently_built_desktop": desktop_input,
                   "artifacts": {path.name: {"sha256": digest(path), "bytes": path.stat().st_size} for path in files},
                   "tools": {name: subprocess.check_output(cmd, text=True).strip() for name, cmd in tools.items()},
                   "sbom_scope": "resolved inventories found in the release source workspace"}, stream, indent=2)
        stream.write("\n")
    for path in files + [provenance] + downloads:
        target = root / path.name
        with path.open("rb") as source, target.open("xb") as destination:
            shutil.copyfileobj(source, destination)
        if path.name == "frankenterm-machines":
            target.chmod(0o755)


if __name__ == "__main__":
    main()
