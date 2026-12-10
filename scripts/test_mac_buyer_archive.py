"""Regression checks for the Finder-unlaunchable multi-root buyer archive."""
import importlib.util
import io
import json
from pathlib import Path
import plistlib
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import warnings
import zipfile

spec = importlib.util.spec_from_file_location(
    "buyer_package", Path(__file__).with_name("package-mac-buyer-download.py"))
package = importlib.util.module_from_spec(spec)
spec.loader.exec_module(package)
download_spec = importlib.util.spec_from_file_location(
    "apple_buyer_downloads", Path(__file__).parent / "release/apple_buyer_downloads.py")
downloads = importlib.util.module_from_spec(download_spec)
download_spec.loader.exec_module(downloads)


class BuyerDownloadTests(unittest.TestCase):
    ref = "v1.0.1-ios.6"
    desktop = "https://github.com/Dicklesworthstone/frankenterm/releases/download/v1/FrankenTerm-full-Mac.zip"

    def test_native_collector_can_stage_both_downloads_and_every_bundle_member(self):
        profile_script = Path(__file__).parent / "release/apple-dsr-profile.py"
        with tempfile.TemporaryDirectory() as directory:
            subprocess.run(["git", "init", "-q", directory], check=True)
            git = ["git", "-C", directory]
            subprocess.run([*git, "-c", "user.name=Test", "-c", "user.email=test@example.com",
                            "-c", "commit.gpgSign=false", "commit", "--allow-empty", "-qm", "fixture"], check=True)
            subprocess.run([*git, "-c", "tag.gpgSign=false", "tag", self.ref], check=True)
            profile = json.loads(subprocess.check_output([
                sys.executable, profile_script, "--checkout", directory, "--host", "native-mac",
                "--objects", directory, "--scratch", directory, "--ref", self.ref,
                "--version", "1.0.1", "--build", "6", "--team", "A123456789",
                "--developer-id", "Developer ID Application: Test (A123456789)",
                "--desktop-archive", "/build/FrankenTerm-full-Mac.zip", "--desktop-sha256", "a" * 64,
            ]))
        target = "darwin/arm64"
        members = [item["name"] for item in profile["workspace_archive_files"][target]]
        assets = profile["workspace_additional_artifacts"][target]
        collected = profile["workspace_binaries"] + members + assets
        self.assertEqual(len(collected), len(set(collected)))
        self.assertIn('"$python_exec" -B scripts/release/package-apple-mobile.py', profile["build_cmd"])
        self.assertIn("FrankenTermExport.app.zip", members)
        self.assertEqual(assets, [downloads.EXPORTER, downloads.DESKTOP])
        for name in assets:
            self.assertIn(downloads.paired_url(self.ref, name), profile["build_cmd"])
            self.assertIn(name + ".minisig", profile["release_contract"]["exact_additional_assets"])

    def test_paired_exporter_is_the_exact_local_build(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(downloads, "urlopen") as opened:
            opened.return_value.__enter__.return_value.status = 200
            archive = Path(directory) / downloads.EXPORTER
            info = {"CFBundleIdentifier": "org.frankenterm.offline-export",
                    "CFBundleShortVersionString": "1.0.1", "CFBundleVersion": "6"}
            with zipfile.ZipFile(archive, "w") as bundle:
                bundle.writestr("FrankenTermExport.app/Contents/Info.plist", plistlib.dumps(info))
            exporter = downloads.paired_url(self.ref)
            downloads.verify(exporter, self.desktop, self.ref, "1.0.1", "6", archive)
            self.assertEqual([call.args[0].full_url for call in opened.call_args_list], [self.desktop])
            with self.assertRaisesRegex(ValueError, "does not match"):
                downloads.verify(exporter, self.desktop, self.ref, "1.0.1", "7", archive)

    def test_standalone_and_other_tags_require_online_downloads(self):
        with patch.object(downloads, "urlopen") as opened:
            opened.return_value.__enter__.return_value.status = 200
            exporter = downloads.paired_url(self.ref)
            downloads.verify(exporter, self.desktop, self.ref, "1.0.1", "6")
            previous = downloads.paired_url("v1.0.1-ios.5")
            downloads.verify(previous, self.desktop, self.ref, "1.0.1", "6", Path(downloads.EXPORTER))
            self.assertEqual([call.args[0].full_url for call in opened.call_args_list],
                             [exporter, self.desktop, previous, self.desktop])

    def test_full_terminal_can_ship_under_the_same_tag(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(downloads, "urlopen") as opened:
            opened.return_value.__enter__.return_value.status = 200
            archive = Path(directory) / downloads.DESKTOP
            desktop_url = downloads.paired_url(self.ref, downloads.DESKTOP)
            exporter_url = downloads.paired_url("v1.0.1-ios.5")
            def save(bundle_id):
                with zipfile.ZipFile(archive, "w") as bundle:
                    bundle.writestr("FrankenTerm.app/Contents/Info.plist",
                                    plistlib.dumps({"CFBundleIdentifier": bundle_id}))
            save("com.dicklesworthstone.frankenterm")
            downloads.verify(exporter_url, desktop_url, self.ref, "1.0.1", "6", desktop_archive=archive)
            self.assertEqual([call.args[0].full_url for call in opened.call_args_list], [exporter_url])
            save("org.frankenterm.offline-export")
            with self.assertRaisesRegex(ValueError, "full Mac terminal"):
                downloads.verify(exporter_url, desktop_url, self.ref, "1.0.1", "6", desktop_archive=archive)

    def test_paired_desktop_cannot_be_replaced_with_an_older_live_download(self):
        with patch.object(downloads, "urlopen") as opened:
            opened.return_value.__enter__.return_value.status = 200
            with self.assertRaisesRegex(ValueError, "desktop ZIP tested with this release"):
                downloads.verify(downloads.paired_url(self.ref), self.desktop, self.ref, "1.0.1", "6",
                                 desktop_archive=Path(downloads.DESKTOP))
            opened.assert_not_called()

    def test_duplicate_or_unpinned_destinations_fail(self):
        with self.assertRaisesRegex(ValueError, "different apps"):
            downloads.verify(self.desktop, self.desktop, self.ref, "1.0.1", "6")
        with self.assertRaisesRegex(ValueError, "pinned"):
            downloads.verify(downloads.paired_url("latest"), self.desktop, self.ref, "1.0.1", "6")


class BuyerArchiveTests(unittest.TestCase):
    def archive(self, extra=(), omitted=(), overrides=None, modes=None, info=None):
        data = io.BytesIO()
        contents = {
            "FrankenTermExport.app/Contents/Info.plist": plistlib.dumps(info if info is not None else {
                "CFBundleIdentifier": "org.frankenterm.offline-export",
                "CFBundleExecutable": "FrankenTermExport",
                "CFBundlePackageType": "APPL",
            }),
            "FrankenTermExport.app/Contents/MacOS/FrankenTermExport": b"executable fixture",
            "FrankenTermExport.app/Contents/MacOS/frankenterm-machines": b"helper fixture",
        }
        contents.update(overrides or {})
        with zipfile.ZipFile(data, "w") as archive:
            for name in list(contents) + list(extra):
                if name not in omitted:
                    entry = zipfile.ZipInfo(name)
                    entry.create_system = 3
                    mode = stat.S_IFDIR | 0o755 if name.endswith("/") else stat.S_IFREG | 0o755
                    entry.external_attr = (modes or {}).get(name, mode) << 16
                    archive.writestr(entry, contents.get(name, b"fixture"))
        data.seek(0)
        return data

    def test_single_app_with_resource_metadata(self):
        package.verify_archive_layout(self.archive(("__MACOSX/._FrankenTermExport.app",)))

    def test_rejects_shipped_multi_root_shape(self):
        with self.assertRaises(ValueError):
            package.verify_archive_layout(self.archive((
                "FrankenTerm.app/Contents/Info.plist",
                "FrankenTerm.app.component-manifest.json")))

    def test_rejects_fake_app_wrapper(self):
        with self.assertRaises(ValueError):
            package.verify_archive_layout(self.archive((
                "FrankenTerm-darwin-arm64.app/FrankenTermExport.app/Contents/Info.plist",)))

    def test_rejects_missing_export_executable(self):
        with self.assertRaises(ValueError):
            package.verify_archive_layout(self.archive(omitted=(
                "FrankenTermExport.app/Contents/MacOS/FrankenTermExport",)))

    def test_rejects_missing_machine_helper(self):
        with self.assertRaises(ValueError):
            package.verify_archive_layout(self.archive(omitted=(
                "FrankenTermExport.app/Contents/MacOS/frankenterm-machines",)))

    def test_rejects_unsafe_paths_including_resource_metadata(self):
        for name in ("FrankenTermExport.app/../outside", "/outside",
                     "FrankenTermExport.app//Contents/file",
                     "FrankenTermExport.app/Contents/./file",
                     "FrankenTermExport.app/Contents\\file",
                     "__MACOSX/../outside"):
            with self.subTest(name=name), self.assertRaises(ValueError):
                package.verify_archive_layout(self.archive((name,)))

    def test_rejects_duplicate_and_case_colliding_entries(self):
        for name in ("FrankenTermExport.app/Contents/Info.plist",
                     "FrankenTermExport.app/Contents/INFO.plist"):
            with self.subTest(name=name), warnings.catch_warnings():
                warnings.simplefilter("ignore", UserWarning)
                with self.assertRaises(ValueError):
                    package.verify_archive_layout(self.archive((name,)))

    def test_rejects_unicode_collisions(self):
        with self.assertRaises(ValueError):
            package.verify_archive_layout(self.archive((
                "FrankenTermExport.app/Contents/é", "FrankenTermExport.app/Contents/e\u0301")))

    def test_rejects_arbitrary_metadata_payload(self):
        with self.assertRaises(ValueError):
            package.verify_archive_layout(self.archive(("__MACOSX/Other.app/._file",)))

    def test_rejects_symlink_and_nonexecutable_launcher(self):
        name = "FrankenTermExport.app/Contents/MacOS/FrankenTermExport"
        for mode in (stat.S_IFLNK | 0o777, stat.S_IFREG | 0o644):
            with self.subTest(mode=mode), self.assertRaises(ValueError):
                package.verify_archive_layout(self.archive(modes={name: mode}))

    def test_rejects_empty_launcher(self):
        with self.assertRaises(ValueError):
            package.verify_archive_layout(self.archive(overrides={
                "FrankenTermExport.app/Contents/MacOS/FrankenTermExport": b""}))

    def test_rejects_wrong_bundle_metadata(self):
        valid = {"CFBundleIdentifier": "org.frankenterm.offline-export",
                 "CFBundleExecutable": "FrankenTermExport", "CFBundlePackageType": "APPL"}
        cases = [{}, []] + [dict(valid, **{key: "Wrong"}) for key in valid]
        for info in cases:
            with self.subTest(info=info), self.assertRaises(ValueError):
                package.verify_archive_layout(self.archive(info=info))

    def test_rejects_file_used_as_directory(self):
        with self.assertRaises(ValueError):
            package.verify_archive_layout(self.archive(("FrankenTermExport.app/Contents",)))

    def test_rejects_corrupt_resource_bytes(self):
        data = self.archive(overrides={"FrankenTermExport.app/Contents/Resources/test": b"unique resource bytes"})
        damaged = data.getvalue().replace(b"unique resource bytes", b"broken resource bytes", 1)
        with self.assertRaises(ValueError):
            package.verify_archive_layout(io.BytesIO(damaged))

    def test_rejects_nonexecutable_helper(self):
        with self.assertRaises(ValueError):
            package.verify_archive_layout(self.archive(modes={
                "FrankenTermExport.app/Contents/MacOS/frankenterm-machines": stat.S_IFREG | 0o644}))

    def test_missing_source_creates_no_archive(self):
        work = Path(tempfile.mkdtemp(prefix="ft-export-missing-test-"))
        output = work / "export.zip"
        with self.assertRaises(ValueError):
            package.write_export_archive(work / "FrankenTermExport.app", output)
        self.assertFalse(output.exists())

    @unittest.skipUnless(sys.platform == "darwin", "Exercises macOS ditto")
    def test_real_production_archive_command_round_trip(self):
        # Retain test artifacts for inspection; never delete user/build data.
        work = Path(tempfile.mkdtemp(prefix="ft-export-archive-test-"))
        fixture = self.archive()
        with zipfile.ZipFile(fixture) as zipped:
            for entry in zipped.infolist():
                path = work / entry.filename
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(zipped.read(entry))
                path.chmod(stat.S_IMODE(entry.external_attr >> 16))
        archive = work / "FrankenTerm-darwin-arm64.app.zip"
        package.write_export_archive(work / "FrankenTermExport.app", archive)
        subprocess.run(["ditto", "-x", "-k", str(archive), str(work / "extracted")],
                       check=True, timeout=60)
        extracted = work / "extracted"
        self.assertEqual([p.name for p in extracted.iterdir()], ["FrankenTermExport.app"])
        self.assertEqual((extracted / "FrankenTermExport.app/Contents/MacOS/FrankenTermExport").read_bytes(),
                         b"executable fixture")
        original_bytes = archive.read_bytes()
        with self.assertRaises(ValueError):
            package.write_export_archive(work / "FrankenTermExport.app", archive)
        self.assertEqual(archive.read_bytes(), original_bytes)


if __name__ == "__main__":
    unittest.main()
