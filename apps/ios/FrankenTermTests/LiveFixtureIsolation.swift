import CryptoKit
import Foundation
import XCTest

// Loopback is not isolation. Require the launcher to bind its preflight to
// these exact endpoints, keys, output path and any optional mux commands.
// This catches stale or mixed environments. The sshd forced command is the
// actual boundary, not a secret in an environment variable.
private enum LiveFixtureIsolation {
    static let receipt = "FT_LIVE_ISOLATION_SHA256"

    static func digest(_ environment: [String: String]) -> String {
        var bytes = Data()
        for name in environment.keys.sorted() where name.hasPrefix("FT_LIVE_") && name != receipt {
            bytes.append(contentsOf: name.utf8)
            bytes.append(0)
            bytes.append(contentsOf: (environment[name] ?? "").utf8)
            bytes.append(0)
        }
        return Data(SHA256.hash(data: bytes)).base64EncodedString()
    }

    static func check(_ environment: [String: String]) throws {
        guard environment.keys.contains(where: { $0.hasPrefix("FT_LIVE_") }) else { return }
        guard environment["FT_LIVE_SSH_PORT"] != nil, environment[receipt] == digest(environment) else {
            throw NSError(domain: "FrankenTerm.LiveFixtureIsolation", code: 1, userInfo: [
                NSLocalizedDescriptionKey: "Refusing unverified live SSH fixture. Run scripts/ios_live_fixture.py."
            ])
        }
    }
}

// XCTest skips the test body on a thrown setup error, including in
// test-without-building runs that never execute Xcode scheme pre-actions.
extension TerminalSessionControllerTests {
    override func setUpWithError() throws {
        try super.setUpWithError()
        try LiveFixtureIsolation.check(ProcessInfo.processInfo.environment)
    }
}

extension LiveSSHTerminalTests {
    override func setUpWithError() throws {
        try super.setUpWithError()
        try LiveFixtureIsolation.check(ProcessInfo.processInfo.environment)
    }
}

final class LiveFixtureIsolationTests: XCTestCase {
    func testNoLiveServer() throws {
        try LiveFixtureIsolation.check([:])
    }

    func testMissingOrStalePreflight() throws {
        var fixture = ["FT_LIVE_SSH_PORT": "12001", "FT_LIVE_SSH_HOST_KEY_B64": "temporary"]
        XCTAssertThrowsError(try LiveFixtureIsolation.check(fixture))
        fixture[LiveFixtureIsolation.receipt] = LiveFixtureIsolation.digest(fixture)
        try LiveFixtureIsolation.check(fixture)
        for name in ["SSH_PORT", "SSH_HOST_KEY_B64", "SSH_KEY_PEM_B64", "SSH_USER", "SSH_OUT",
                     "SSH_DEFAULT_MUX_PORT", "MUX_COMMAND", "LARGE_MUX_COMMAND", "MUX_RESTART"] {
            var changed = fixture
            changed["FT_LIVE_" + name] = "changed"
            XCTAssertThrowsError(try LiveFixtureIsolation.check(changed), name)
        }
    }
}
