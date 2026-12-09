"""Run one DSR native signing command in the same macOS user's login session."""
import os
import pathlib
import plistlib
import re
import subprocess
import sys
import tempfile
import time
import uuid

if len(sys.argv) < 2 or not os.path.isabs(sys.argv[1]):
    raise SystemExit("Pass the absolute executable and its arguments")
os.umask(0o077)
job = pathlib.Path(tempfile.mkdtemp(prefix="ft-ios-signing-", dir="/private/tmp"))
label = "org.frankenterm.dsr.release." + uuid.uuid4().hex
domain = "gui/" + str(os.getuid())
log = job / "native.log"
log.touch(exist_ok=False)
env_names = ("PATH", "DEVELOPER_DIR", "DSR_RELEASE_GIT_SHA", "DSR_RELEASE_GIT_REF",
             "DSR_SOURCE_REPOSITORY", "CARGO_TARGET_DIR", "CARGO_BUILD_JOBS",
             "RCH_REQUIRE_REMOTE", "FT_IOS_VERSION", "FT_IOS_BUILD", "FT_APPLE_TEAM_ID",
             "FT_INCLUDED_MAC_DOWNLOAD_URL", "FT_FULL_MAC_DOWNLOAD_URL", "FT_MAC_DEVELOPER_ID",
             "FT_PAIRED_DESKTOP_ARCHIVE", "FT_PAIRED_DESKTOP_SHA256")
spec = {"Label": label, "ProgramArguments": sys.argv[1:], "WorkingDirectory": os.getcwd(),
        "StandardOutPath": str(log), "StandardErrorPath": str(log), "RunAtLoad": True,
        "KeepAlive": False, "EnvironmentVariables": {k: os.environ[k] for k in env_names if k in os.environ}}
plist = job / "signing.plist"
with plist.open("xb") as stream:
    plistlib.dump(spec, stream)
subprocess.run(["/bin/launchctl", "bootstrap", domain, str(plist)], check=True)
try:
    deadline = time.monotonic() + 7200
    with log.open("rb") as output:
        while time.monotonic() < deadline:
            state = subprocess.run(["/bin/launchctl", "print", domain + "/" + label],
                                   check=True, capture_output=True, text=True).stdout
            while chunk := output.read(65536):
                sys.stdout.buffer.write(chunk)
                sys.stdout.buffer.flush()
            exit_code = re.search(r"(?m)^\s*last exit code = (-?\d+)", state)
            if exit_code and re.search(r"(?m)^\s*state = (not running|exited)\s*$", state):
                raise SystemExit(int(exit_code[1]))
            time.sleep(1)
    raise SystemExit("Signing command exceeded its native build deadline")
finally:
    subprocess.run(["/bin/launchctl", "bootout", domain + "/" + label], check=False)
