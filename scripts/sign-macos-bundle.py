#!/usr/bin/env python3
"""Sign a freshly assembled Mac bundle inside-out before manifest generation.

Optional notarization uses the existing ASC authentication and requires accepted,
stapled, Gatekeeper-validated output. Preserve upstream entitlements and enable
Apple's hardened-runtime JIT permission for the bundled Chromium renderer.
"""
import os
import json
import pathlib
import plistlib
import subprocess
import sys
import tempfile


def verify_native_browser(root: pathlib.Path) -> None:
    resources = root / 'Contents/Resources'
    manifest = resources / 'browser-runtime.source-manifest.json'
    if not manifest.is_file():
        info = plistlib.loads((root / 'Contents/Info.plist').read_bytes())
        if info.get('CFBundleIdentifier') == 'com.dicklesworthstone.frankenterm':
            raise ValueError('Desktop browser source manifest is missing')
        return  # The standalone Mac exporter has no browser component.
    contracts = json.loads(manifest.read_bytes())['contracts']
    runtime = (resources / 'browser-runtime').resolve(strict=True)
    paths = []
    for key in ('browser.node.path', 'browser.playwright.module-path', 'browser.chromium.executable-path'):
        path = (runtime / contracts[key]).resolve(strict=True)
        if not path.is_relative_to(runtime):
            raise ValueError(f'{key} escapes the bundled browser runtime')
        paths.append(path)
    node, playwright, chromium = paths
    if os.uname().machine not in subprocess.check_output(['lipo', '-archs', node], text=True).split():
        print('Cross-compiled browser requires a runtime check on its target architecture.')
        return
    # A signed renderer can reach browser launch but fail when V8 creates a page.
    script = '''
        const [modulePath, executablePath] = process.argv.slice(1);
        (async () => {
            const browser = await require(modulePath).chromium.launch({executablePath, headless: true});
            try {
                const page = await browser.newPage();
                await page.goto('data:text/html,<title>FrankenTerm</title>');
                if (await page.title() !== 'FrankenTerm') throw Error('Failed to render the offline test page');
                const answer = await page.evaluate(async () => {
                    // A module exporting answer() -> i32, whose body returns 42.
                    const module = Uint8Array.of(
                        0,97,115,109,1,0,0,0, 1,5,1,96,0,1,127, 3,2,1,0,
                        7,10,1,6,97,110,115,119,101,114,0,0, 10,6,1,4,0,65,42,11
                    );
                    const {instance} = await WebAssembly.instantiate(module);
                    return instance.exports.answer();
                });
                if (answer !== 42) throw Error('The signed renderer failed to execute WebAssembly');
            } finally {
                await browser.close();
            }
        })().catch(error => { console.error(error); process.exitCode = 1; });
    '''
    subprocess.run([node, '-e', script, playwright, chromium], check=True, timeout=90)


def sign_bundle(root: pathlib.Path, identity: str) -> None:
    if not identity.startswith('Developer ID Application: '):
        raise ValueError('an explicit Developer ID Application identity is required')
    if root.is_symlink() or not root.is_dir() or root.suffix != '.app':
        raise ValueError('expected a plain application bundle directory')
    if not (root / 'Contents/Info.plist').is_file():
        raise ValueError('application Info.plist is missing')
    magic = {bytes.fromhex(value) for value in (
        'feedface', 'cefaedfe', 'feedfacf', 'cffaedfe',
        'cafebabe', 'bebafeca', 'cafebabf', 'bfbafeca',
    )}
    binaries = []
    bundles = []
    for base, directories, files in os.walk(root, followlinks=False):
        for name in directories:
            path = pathlib.Path(base) / name
            if not path.is_symlink() and path.suffix in {'.app', '.framework', '.xpc', '.appex'}:
                bundles.append(path)
        for name in files:
            path = pathlib.Path(base) / name
            if path.is_symlink() or not path.is_file():
                continue
            with path.open('rb') as handle:
                if handle.read(4) not in magic:
                    continue
            # Java class files share a fat-Mach-O magic; inspect actual format.
            kind = subprocess.run(['file', '-b', str(path)], check=True,
                                  capture_output=True, text=True, timeout=30).stdout
            if 'Mach-O' in kind:
                binaries.append(path)
    if not binaries:
        raise ValueError('bundle contains no Mach-O code')
    ordered = sorted(binaries, key=str)
    ordered += sorted(bundles, key=lambda path: (-len(path.parts), str(path)))
    ordered.append(root)
    renderer_pattern = (
        'Contents/Resources/browser-runtime/runtime/browsers/chromium-*/chrome-mac-*/'
        'Google Chrome for Testing.app/Contents/Frameworks/Google Chrome for Testing Framework.framework/'
        'Versions/*/Helpers/Google Chrome for Testing Helper (Renderer).app'
    )
    for path in ordered:
        command = ['codesign', '--force', '--sign', identity, '--timestamp', '--options', 'runtime']
        if path.relative_to(root).match(renderer_pattern):
            info = plistlib.loads((path / 'Contents/Info.plist').read_bytes())
            if info.get('CFBundleIdentifier') != 'com.google.chrome.for.testing.helper.renderer':
                raise ValueError(f'unexpected Chromium renderer bundle identifier: {path}')
            # The pinned Chrome for Testing renderer is ad-hoc signed upstream. Applying
            # hardened runtime without allow-jit prevents V8 from opening its first page.
            existing = subprocess.check_output(['codesign', '-d', '--entitlements', '-', '--xml', str(path)])
            entitlements = plistlib.loads(existing) if existing else {}
            entitlements['com.apple.security.cs.allow-jit'] = True
            with tempfile.NamedTemporaryFile(suffix='.plist') as temporary:
                plistlib.dump(entitlements, temporary)
                temporary.flush()
                subprocess.run(command + ['--entitlements', temporary.name, str(path)], check=True, timeout=120)
        else:
            subprocess.run(command + ['--preserve-metadata=entitlements', str(path)], check=True, timeout=120)
    subprocess.run(['codesign', '--verify', '--deep', '--strict', str(root)],
                   check=True, timeout=120)
    verify_native_browser(root)
    print(f'Developer ID signed {len(binaries)} Mach-O files and {len(bundles) + 1} bundles; notarization pending.')


def notarization_paths(root: pathlib.Path):
    archive = root.with_suffix('.notarization.zip')
    receipt = root.with_suffix('.notarization.json')
    # exists() follows symlinks, so a dangling link also needs an explicit
    # refusal before signing can change the previously assembled bundle.
    if any(path.exists() or path.is_symlink() for path in (archive, receipt)):
        raise ValueError('retain prior notarization evidence; use a fresh output directory')
    return archive, receipt


def notarize_bundle(root: pathlib.Path) -> None:
    archive, receipt = notarization_paths(root)
    subprocess.run(['ditto', '-c', '-k', '--keepParent', str(root), str(archive)],
                   check=True, timeout=600)
    try:
        result = subprocess.run([
            'asc', 'notarization', 'submit', '--file', str(archive), '--wait',
            '--timeout', '1h', '--output', 'json',
        ], capture_output=True, text=True, timeout=3700)
    except subprocess.TimeoutExpired as error:
        def text(value):
            return value.decode('utf-8', errors='replace') if isinstance(value, bytes) else (value or '')
        with receipt.open('x') as output:
            json.dump({'timed_out': True, 'stdout': text(error.stdout), 'stderr': text(error.stderr)}, output)
        raise RuntimeError(f'notarization outcome unknown; reconcile {receipt} before retrying') from error
    # Retain Apple's response even on rejection; never turn a retry into an
    # unnoticed duplicate submission or treat a transport timeout as acceptance.
    with receipt.open('x') as output:
        json.dump({'returncode': result.returncode, 'stdout': result.stdout, 'stderr': result.stderr}, output)
    if result.returncode:
        raise RuntimeError(f'notarization did not complete successfully; inspect {receipt}')
    try:
        response = json.loads(result.stdout)
    except json.JSONDecodeError as error:
        raise RuntimeError(f'could not parse Apple notarization response; inspect {receipt}') from error
    attributes = response.get('data', {}).get('attributes', {})
    if attributes.get('status') != 'Accepted':
        raise RuntimeError(f'notarization acceptance is unproven; inspect {receipt}')
    subprocess.run(['xcrun', 'stapler', 'staple', str(root)], check=True, timeout=120)
    subprocess.run(['xcrun', 'stapler', 'validate', str(root)], check=True, timeout=120)
    subprocess.run(['codesign', '--verify', '--deep', '--strict', str(root)],
                   check=True, timeout=120)
    subprocess.run(['spctl', '--assess', '--type', 'execute', str(root)],
                   check=True, timeout=120)
    print('Apple notarization accepted; stapled ticket and Gatekeeper assessment passed.')


if __name__ == '__main__':
    if len(sys.argv) not in (3, 4) or (len(sys.argv) == 4 and sys.argv[3] != '--notarize'):
        raise SystemExit('usage: sign-macos-bundle.py FRESH_APP_BUNDLE DEVELOPER_ID_IDENTITY [--notarize]')
    root = pathlib.Path(sys.argv[1])
    # Refuse a retry before codesign can alter previously qualified bytes.
    if len(sys.argv) == 4:
        notarization_paths(root)
    sign_bundle(root, sys.argv[2])
    if len(sys.argv) == 4:
        notarize_bundle(root)
