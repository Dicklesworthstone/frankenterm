#!/usr/bin/env python3
"""Run hosted iOS tests with fresh, loopback-only Mac SSH fixtures."""

import argparse
import base64
import hashlib
import os
from pathlib import Path
import pwd
import re
import shlex
import socket
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack, contextmanager

PREFIX = "TEST_RUNNER_"
SFTP = "/usr/libexec/sftp-server"
ATTACH = "ft-fixture-attach"
# Exact WorkspaceNativeSSHConnection.discoverMuxCommand in build 32.
# Even on the optional dedicated port never evaluate the incoming shell text.
DISCOVERY = "219d7540826b60e7c213088a11cae8dd559f8092c21c5758dc8a37372d82e3c8"


def isolated_env(root):
    env = {key: str(root) for key in (
        "HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR",
        "XDG_DATA_HOME", "XDG_STATE_HOME", "ZDOTDIR")}
    env.update(USER=pwd.getpwuid(os.getuid()).pw_name, PATH="/usr/bin:/bin:/usr/sbin:/sbin",
               LANG="en_US.UTF-8", SHELL="/bin/zsh", FRANKENTERM_UNIX_SOCKET=str(root / "empty.sock"))
    return env


def allow_attach(root, original):
    """Recognize the two loss simulations without invoking a shell."""
    if original == ATTACH:
        return True
    prefix = re.escape(str(root / "files" / "result"))
    missing = re.fullmatch(r"test ! -e (" + prefix + r"\.nomux-[0-9A-F]{8}) && " + ATTACH, original)
    if missing:
        return not os.path.lexists(missing[1])
    once = re.fullmatch(r"test ! -e (" + prefix + r"\.mux-once-[0-9A-F]{8}) && \{ : > \1; "
                        + ATTACH + r"; \}", original)
    if once:
        try:
            Path(once[1]).touch(exist_ok=False)
            return True
        except FileExistsError:
            return False
    return False


def dispatch(root, mode):
    """sshd ForceCommand. No incoming exec string is ever executed."""
    env = isolated_env(root)
    original = os.environ.get("SSH_ORIGINAL_COMMAND")
    os.chdir(root)
    if original is None:
        env["TERM"] = "xterm-256color"
        os.execve("/bin/zsh", ["zsh", "-f"], env)
    if original == SFTP:
        os.execve(SFTP, [SFTP, "-d", str(root / "files")], env)
    if original == "ft-fixture-probe":
        print(root.name, mode)
        return 0
    if (mode == "mux" and allow_attach(root, original)) or (
            mode == "default" and hashlib.sha256(os.fsencode(original)).hexdigest() == DISCOVERY):
        # Use only the server created by this run, never ft's implicit socket.
        endpoint = root / "mux.sock"
        if endpoint.is_socket() and not endpoint.is_symlink():
            os.execve("/usr/bin/nc", ["nc", "-U", str(endpoint)], env)
    return 1


@contextmanager
def running(root, name, args, ready):
    with (root / (name + ".log")).open("xb") as log:
        proc = subprocess.Popen(args, cwd=root, env=isolated_env(root),
                                stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)
        try:
            for _ in range(150):
                if proc.poll() is not None:
                    raise RuntimeError(f"{name} exited during startup. See {log.name}")
                if ready():
                    yield
                    return
                time.sleep(0.1)
            raise TimeoutError(name)
        finally:
            if proc.poll() is None:
                proc.terminate()
            proc.wait(timeout=10)


def start_mux(stack, root, binary):
    config = root / "fixture.toml"
    endpoint = root / "mux.sock"
    config.write_text(f'''automatically_reload_config = false
default_cwd = "{root}"
default_prog = ["/bin/zsh", "-f"]
[[unix_domains]]
name = "fixture"
socket_path = "{endpoint}"
''')
    stack.enter_context(running(root, "desktop", [binary.resolve(strict=True), "--config-file", config],
                                endpoint.is_socket))


def key(root, name):
    subprocess.run(["/usr/bin/ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", root / name],
                   check=True, timeout=10)


def listen(stack, root, mode, host="host"):
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = str(reservation.getsockname()[1])
    python = shlex.quote(sys.executable)
    script = shlex.quote(str(Path(__file__).resolve()))
    pid = root / (mode + ".pid")
    config = root / (mode + ".conf")
    config.write_text(f"""ListenAddress 127.0.0.1
Port {port}
LogLevel VERBOSE
HostKey {root}/{host}
PidFile {pid}
AuthorizedKeysFile {root}/client.pub
AllowUsers {pwd.getpwuid(os.getuid()).pw_name}
AuthenticationMethods publickey
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM no
PermitUserRC no
SetEnv FRANKENTERM_UNIX_SOCKET={root}/empty.sock ZDOTDIR={root}
ForceCommand {python} -I -B {script} dispatch {root} {mode}
DisableForwarding yes
PerSourcePenalties no
PermitTunnel no
Subsystem sftp {SFTP}
""")
    stack.enter_context(running(root, mode, ["/usr/sbin/sshd", "-D", "-e", "-f", config], pid.exists))
    pin = root / (mode + ".known")
    public = " ".join((root / (host + ".pub")).read_text().split()[:2])
    pin.write_text(f"[127.0.0.1]:{port} {public}\n")
    client = ["/usr/bin/ssh", "-F", "/dev/null", "-oBatchMode=yes", "-oIdentitiesOnly=yes",
              "-oIdentityAgent=none", "-oStrictHostKeyChecking=yes", "-oGlobalKnownHostsFile=/dev/null",
              "-oUserKnownHostsFile=" + str(pin), "-i", root / "client", "-p", port, "127.0.0.1"]
    probe = subprocess.run([*client, "ft-fixture-probe"], check=True, capture_output=True, timeout=10)
    if probe.stdout != f"{root.name} {mode}\n".encode():
        raise RuntimeError("Unexpected SSH dispatcher")
    refused = subprocess.run([*client, "printf unexpected"], capture_output=True, timeout=10, check=False)
    if refused.returncode != 1 or refused.stdout:
        raise RuntimeError("Test server allowed arbitrary execution")
    return port, client


def runner_environment(settings):
    env = dict(os.environ)
    for name in env:
        if name.startswith(("FT_LIVE_", PREFIX + "FT_LIVE_")):
            raise RuntimeError("Refusing inherited live test settings. Start with a clean environment.")
    digest = hashlib.sha256()
    for name, value in sorted(settings.items()):
        digest.update(f"{name}\0{value}\0".encode())
        env[PREFIX + name] = value
    env[PREFIX + "FT_LIVE_ISOLATION_SHA256"] = base64.b64encode(digest.digest()).decode()
    return env


@contextmanager
def fixture(mux_server=None, default_mux=False):
    if default_mux and mux_server is None:
        raise ValueError("Default mux tests require a disposable mux server")
    if os.getuid() == 0:
        raise RuntimeError("Run as an unprivileged user")
    # sshd StrictModes verifies parents up to the home directory. Never put
    # authorized keys under a world-writable ancestor such as /private/tmp.
    home = pwd.getpwuid(os.getuid()).pw_dir
    if not re.fullmatch(r"/[a-zA-Z0-9_./-]+", home):
        raise ValueError("Unsafe home path for the sshd configuration")
    root = Path(tempfile.mkdtemp(prefix=".ft-ios-", dir=home))
    (root / "files").mkdir(mode=0o700)
    for name in ("client", "host", "other"):
        key(root, name)
    with ExitStack() as stack:
        if mux_server:
            start_mux(stack, root, mux_server)
        port, client = listen(stack, root, "mux" if mux_server else "plain")
        impostor, _ = listen(stack, root, "impostor", "other")
        settings = {
            "FT_LIVE_SSH_PORT": port, "FT_LIVE_SSH_IMPOSTOR_PORT": impostor,
            "FT_LIVE_SSH_USER": pwd.getpwuid(os.getuid()).pw_name,
            "FT_LIVE_SSH_KEY_PEM_B64": base64.b64encode((root / "client").read_bytes()).decode(),
            "FT_LIVE_SSH_HOST_KEY_B64": (root / "host.pub").read_text().split()[1],
            "FT_LIVE_SSH_OUT": str(root / "files" / "result"),
        }
        if mux_server:
            settings["FT_LIVE_MUX_COMMAND"] = ATTACH
        if default_mux:
            settings["FT_LIVE_SSH_DEFAULT_MUX_PORT"], _ = listen(stack, root, "default")
        yield runner_environment(settings), client, root


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mux-server", type=Path)
    parser.add_argument("--default-mux", action="store_true")
    parser.add_argument("command", nargs="+")
    options = parser.parse_args()
    with fixture(options.mux_server, options.default_mux) as (env, _, _):
        subprocess.run(["/bin/launchctl", "asuser", str(os.getuid()),
                        Path.home() / ".local/bin/ensure-simulator-audio-safe", "prepare"], check=True, timeout=60)
        return subprocess.run(options.command, env=env, check=False, timeout=3600).returncode


if __name__ == "__main__":
    if len(sys.argv) == 4 and sys.argv[1] == "dispatch":
        sys.exit(dispatch(Path(sys.argv[2]), sys.argv[3]))
    sys.exit(main())
