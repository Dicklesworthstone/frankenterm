"""Verify the app Xcode re-signed inside a locally exported App Store IPA."""
import pathlib
import plistlib
import re
import subprocess
import sys
import tempfile


def verify(archive_app: pathlib.Path, ipa: pathlib.Path, team: str) -> None:
    if not re.fullmatch(r"[A-Z0-9]{10}", team):
        raise ValueError("invalid Apple team identifier")
    archived = plistlib.loads((archive_app / "Info.plist").read_bytes())
    with tempfile.TemporaryDirectory(prefix="store-export-", dir=ipa.parent) as directory:
        work = pathlib.Path(directory)
        unpacked = work / "unpacked"
        subprocess.run(["ditto", "-x", "-k", ipa, unpacked], check=True)
        apps = list((unpacked / "Payload").glob("*.app"))
        if len(apps) != 1 or apps[0].name != archive_app.name or apps[0].is_symlink():
            raise ValueError("unexpected IPA app payload")
        app = apps[0]
        info = plistlib.loads((app / "Info.plist").read_bytes())
        identity_keys = ["CFBundleIdentifier", "CFBundleVersion", "CFBundleShortVersionString",
                         "CFBundleSupportedPlatforms", "UIDeviceFamily", "FTIncludedMacDownloadURL"]
        # Earlier archives shipped only the exporter link. Preserve their verification path.
        if "FTFullMacDownloadURL" in archived or "FTFullMacDownloadURL" in info:
            identity_keys.append("FTFullMacDownloadURL")
        for key in identity_keys:
            if key not in archived or info.get(key) != archived[key]:
                raise ValueError(f"exported {key} differs from the archive")
        bundle_id = "org.frankenterm.mobile"
        requirement = f'=anchor apple generic and identifier "{bundle_id}" and certificate leaf[subject.OU] = "{team}"'
        subprocess.run(["codesign", "--verify", "--deep", "--strict", "-R", requirement, app], check=True)
        entitlements = plistlib.loads(subprocess.check_output(["codesign", "-d", "--entitlements", "-", "--xml", app]))
        profile = plistlib.loads(subprocess.check_output(["security", "cms", "-D", "-i", app / "embedded.mobileprovision"]))
        allowed = profile["Entitlements"]
        if ("ProvisionedDevices" in profile or profile.get("ProvisionsAllDevices")
                or allowed.get("get-task-allow") is not False or entitlements.get("get-task-allow")):
            raise ValueError("expected App Store provisioning with debugging disabled")
        if team not in profile["TeamIdentifier"] or any(
            values.get("application-identifier") != f"{team}.{bundle_id}"
            or values.get("com.apple.developer.team-identifier") != team
            for values in (allowed, entitlements)
        ):
            raise ValueError("exported app and provisioning profile disagree on the application or team")
        # The profile can authorize several certificates. Match the leaf that actually signed this IPA.
        subprocess.run(["codesign", "-d", f"--extract-certificates={work / 'signer-'}", app], check=True)
        if (work / "signer-0").read_bytes() not in profile["DeveloperCertificates"]:
            raise ValueError("IPA signer is absent from the embedded provisioning profile")


if __name__ == "__main__":
    archived_app, exported_ipa, team_id = sys.argv[1:]
    verify(pathlib.Path(archived_app), pathlib.Path(exported_ipa), team_id)
