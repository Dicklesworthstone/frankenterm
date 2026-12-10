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

LAUNCHCTL_TIMEOUT_SECONDS = 15


def signing_exit_status(report):
    # The first state describes the job. The report can contain additional
    # states for its nested resource coalitions.
    state = re.search(r"(?m)^([ \t]+)state = ([^\r\n]+)", report)
    if state is None or state[2].strip() not in ("not running", "exited"):
        return None
    indent = re.escape(state[1])
    terminated = re.search(rf"(?m)^{indent}last terminating signal = (?:[^\r\n]+: )?([1-9]\d*)[ \t]*$", report)
    if terminated:
        number = int(terminated[1])
        return 128 + number, number
    exit_code = re.search(rf"(?m)^{indent}last exit code = (-?\d+)[ \t]*$", report)
    return (int(exit_code[1]), None) if exit_code else None


def main(arguments):
    if not arguments or not os.path.isabs(arguments[0]):
        raise SystemExit("Pass the absolute executable and its arguments")
    os.umask(0o077)
    job = pathlib.Path(tempfile.mkdtemp(prefix="ft-ios-signing-", dir="/private/tmp"))
    label = "org.frankenterm.dsr.release." + uuid.uuid4().hex
    domain = "gui/" + str(os.getuid())
    service = domain + "/" + label
    log = job / "native.log"
    log.touch(exist_ok=False)
    env_names = ("PATH", "DEVELOPER_DIR", "DSR_RELEASE_GIT_SHA", "DSR_RELEASE_GIT_REF",
                 "DSR_SOURCE_REPOSITORY", "CARGO_TARGET_DIR", "CARGO_BUILD_JOBS",
                 "RCH_REQUIRE_REMOTE", "FT_IOS_VERSION", "FT_IOS_BUILD", "FT_APPLE_TEAM_ID",
                 "FT_INCLUDED_MAC_DOWNLOAD_URL", "FT_FULL_MAC_DOWNLOAD_URL", "FT_MAC_DEVELOPER_ID",
                 "FT_PAIRED_DESKTOP_ARCHIVE", "FT_PAIRED_DESKTOP_SHA256")
    spec = {"Label": label, "ProgramArguments": arguments, "WorkingDirectory": os.getcwd(),
            "StandardOutPath": str(log), "StandardErrorPath": str(log), "RunAtLoad": True,
            "KeepAlive": False, "EnvironmentVariables": {k: os.environ[k] for k in env_names if k in os.environ}}
    plist = job / "signing.plist"
    with plist.open("xb") as stream:
        plistlib.dump(spec, stream)
    try:
        subprocess.run(["/bin/launchctl", "bootstrap", domain, str(plist)],
                       check=True, timeout=LAUNCHCTL_TIMEOUT_SECONDS)
        deadline = time.monotonic() + 7200
        with log.open("rb") as output:
            while (remaining := deadline - time.monotonic()) > 0:
                report = subprocess.run(["/bin/launchctl", "print", service],
                                        check=True, capture_output=True, text=True,
                                        timeout=min(remaining, LAUNCHCTL_TIMEOUT_SECONDS)).stdout
                while time.monotonic() < deadline and (chunk := output.read(65536)):
                    sys.stdout.buffer.write(chunk)
                    sys.stdout.buffer.flush()
                if time.monotonic() >= deadline:
                    break
                result = signing_exit_status(report)
                if result is not None:
                    exit_code, terminating_signal = result
                    if terminating_signal is not None:
                        print(f"Signing command terminated by signal {terminating_signal}.", file=sys.stderr)
                    return exit_code
                time.sleep(1)
        raise SystemExit("Signing command exceeded its native build deadline")
    finally:
        try:
            subprocess.run(["/bin/launchctl", "bootout", service],
                           check=False, timeout=LAUNCHCTL_TIMEOUT_SECONDS)
        except subprocess.TimeoutExpired:
            print("Cleanup of the native signing job timed out.", file=sys.stderr)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
