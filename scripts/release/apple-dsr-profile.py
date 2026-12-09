#!/usr/bin/env python3
"""Render an isolated frankenterm-ios DSR repos.d profile for a pinned Apple release."""
import argparse
import json
from pathlib import Path, PurePosixPath
import re
import shlex
import subprocess
from apple_buyer_downloads import ARCHIVED_EXPORTER, DESKTOP, EXPORTER, paired_url


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name, help_text in (
        ("checkout", "clean source checkout on the DSR controller"),
        ("host", "admitted native Apple host in the DSR host registry"),
        ("objects", "absolute path to the Git object repository on the native host"),
        ("scratch", "absolute native build volume with space for both Xcode products"),
        ("ref", "release tag present in both the controller and native object repository"),
        ("version", "iOS marketing version"), ("build", "iOS build number"),
        ("team", "Apple signing team ID"), ("developer-id", "Mac Developer ID Application identity"),
    ):
        parser.add_argument("--" + name, required=True, help=help_text)
    parser.add_argument("--exporter-url", help="use an existing pinned exporter download instead of the paired release asset")
    desktop = parser.add_mutually_exclusive_group()
    desktop.add_argument("--desktop-url", help="pinned download for the full Mac terminal")
    desktop.add_argument("--desktop-archive", help="absolute path to a qualified full Mac ZIP on the native build host")
    parser.add_argument("--desktop-sha256", help="SHA-256 of that independently built full Mac ZIP")
    parser.add_argument("--login-session", action="store_true", help="use the signing user's existing macOS login session")
    args = parser.parse_args()
    if args.desktop_archive:
        if not PurePosixPath(args.desktop_archive).is_absolute() or not re.fullmatch(r"[0-9a-f]{64}", args.desktop_sha256 or ""):
            parser.error("--desktop-archive requires an absolute native path and --desktop-sha256")
    elif args.desktop_sha256:
        parser.error("--desktop-sha256 requires --desktop-archive")
    elif not args.exporter_url and not args.desktop_url:
        parser.error("identify the full Mac terminal with --desktop-url or --desktop-archive")
    root = Path(args.checkout).resolve(strict=True)
    if not all(PurePosixPath(path).is_absolute() for path in (args.objects, args.scratch)):
        parser.error("--objects and --scratch must be absolute paths on the native host")
    if (not re.fullmatch(r"[A-Z0-9]{10}", args.team)
            or not re.fullmatch(r"[0-9]+\.[0-9]+(?:\.[0-9]+)?", args.version)
            or not re.fullmatch(r"[1-9][0-9]*", args.build)
            or not args.developer_id.startswith("Developer ID Application: ")
            or not args.developer_id.endswith(f"({args.team})")):
        parser.error("invalid release version, build or signing identity")
    tag = "refs/tags/" + args.ref
    subprocess.run(["git", "check-ref-format", tag], check=True)
    revision = subprocess.check_output(["git", "--no-replace-objects", "-C", root,
                                       "rev-parse", "--verify", tag + "^{commit}"], text=True).strip()
    env = {"DSR_RELEASE_GIT_SHA": revision, "DSR_RELEASE_GIT_REF": args.ref,
           "DSR_SOURCE_REPOSITORY": args.objects, "FT_APPLE_TEAM_ID": args.team,
           "FT_IOS_VERSION": args.version, "FT_IOS_BUILD": args.build,
           "FT_MAC_DEVELOPER_ID": args.developer_id, "FT_INCLUDED_MAC_DOWNLOAD_URL": args.exporter_url or paired_url(args.ref)}
    if args.desktop_url:
        env["FT_FULL_MAC_DOWNLOAD_URL"] = args.desktop_url
    if args.desktop_archive:
        env.update(FT_FULL_MAC_DOWNLOAD_URL=paired_url(args.ref, DESKTOP),
                   FT_PAIRED_DESKTOP_ARCHIVE=args.desktop_archive, FT_PAIRED_DESKTOP_SHA256=args.desktop_sha256)
    lines = ["set -eu"] + [f"export {name}={shlex.quote(value)}" for name, value in env.items()]
    lines += [
        'test "$(git --no-replace-objects -C "$DSR_SOURCE_REPOSITORY" rev-parse --verify "refs/tags/$DSR_RELEASE_GIT_REF^{commit}")" = "$DSR_RELEASE_GIT_SHA"',
        'bash scripts/atomic-component-manifest.sh verify-source --root "$PWD" --repository "$DSR_SOURCE_REPOSITORY" --source-revision "$DSR_RELEASE_GIT_SHA"',
        # DSR has already dispatched this native build to the selected Apple host.
        'export RCH_REQUIRE_REMOTE=0 CARGO_BUILD_JOBS=2',
        'python_exec=$(command -v python3)',
    ]
    # Local imports must leave the immutable native source export byte-for-byte intact.
    invocation = '"$python_exec" -B scripts/release/package-apple-mobile.py ' + shlex.quote(args.scratch)
    if args.login_session:
        invocation = '"$python_exec" scripts/release/apple-login-session.py ' + invocation
    lines.append(invocation)
    members = ["FrankenTerm.ipa", "FrankenTerm.xcarchive.zip", ARCHIVED_EXPORTER,
               "apple-release.json", "apple.cdx.json", "native-library-inputs.json"]
    target = "darwin/arm64"
    downloads = [EXPORTER, DESKTOP] if args.desktop_archive else [EXPORTER]
    profile = {
        "tool_name": "frankenterm-ios", "repo": "Dicklesworthstone/frankenterm", "language": "swift",
        "local_path": str(root), "targets": [target], "act_job_map": {target: None},
        "cross_compile": {target: {"host": args.host}}, "binary_name": "frankenterm-machines",
        "workspace_binaries": ["frankenterm-machines"],
        "workspace_archive_files": {target: [{"name": name, "executable": False} for name in members]},
        "workspace_additional_artifacts": {target: downloads},
        "artifact_naming": "FrankenTerm-Apple-${arch}", "archive_format": {"darwin": "zip"},
        "release_contract": {"checksum_sidecar": "sha256", "minisign_public_key_file": "release/minisign.pub",
                             "exact_primary_assets": {target: "FrankenTerm-Apple-arm64.zip"},
                             "exact_additional_assets": [asset + suffix for asset in downloads for suffix in ("", ".sha256", ".minisig")]
                                                        + ["SHA256SUMS", "SHA256SUMS.minisig"]},
        "build_cmd": "\n".join(lines),
    }
    print(json.dumps(profile, indent=2))


if __name__ == "__main__":
    main()
