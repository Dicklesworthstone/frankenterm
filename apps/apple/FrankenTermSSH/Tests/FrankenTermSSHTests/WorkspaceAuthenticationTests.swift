import Foundation
import XCTest
@testable import FrankenTermKit
@testable import FrankenTermSSH
@testable import FrankenTermSSHIntegration
#if canImport(CryptoKit)
import CryptoKit
#else
import Crypto
#endif

// Real import and production signing with synthetic memory-backed side effects.
// Only the encryption operations irrelevant to this authentication fixture refuse.
struct SSHWorkspaceTestCryptography: AirGapCryptography {
    func sha256(_ bytes: Data) -> Data { Data(SHA256.hash(data: bytes)) }
    func ed25519PublicKey(seed: Data) throws -> Data {
        try Curve25519.Signing.PrivateKey(rawRepresentation: seed).publicKey.rawRepresentation
    }
    func ecdsaPublicKey(scalar: Data, curve: SSHECDSACurve) throws -> Data {
        switch curve {
        case .nistp256: try P256.Signing.PrivateKey(rawRepresentation: scalar).publicKey.x963Representation
        case .nistp384: try P384.Signing.PrivateKey(rawRepresentation: scalar).publicKey.x963Representation
        case .nistp521: try P521.Signing.PrivateKey(rawRepresentation: scalar).publicKey.x963Representation
        }
    }
    func hmacSHA1(key: Data, message: Data) throws -> Data { throw SSHAuthenticationError.unavailable }
    func randomBytes(count: Int) throws -> Data { throw SSHAuthenticationError.unavailable }
    func seal(_ plaintext: Data, secret: Data, salt: Data, nonce: Data, aad: Data) throws -> Data { throw SSHAuthenticationError.unavailable }
    func open(_ ciphertextAndTag: Data, secret: Data, salt: Data, nonce: Data, aad: Data) throws -> Data { throw SSHAuthenticationError.unavailable }
    func bcryptPBKDF(passphrase: Data, salt: Data, rounds: UInt32, outputByteCount: Int) throws -> Data { throw SSHAuthenticationError.unavailable }
    func decryptAESCTR(_ ciphertext: Data, key: Data, iv: Data) throws -> Data { throw SSHAuthenticationError.unavailable }
    func decryptAESCBC(_ ciphertext: Data, key: Data, iv: Data) throws -> Data { throw SSHAuthenticationError.unavailable }
}

private actor WorkspaceTestPasswordPrompt: WorkspaceSSHPasswordPrompting {
    private(set) var calls = 0
    func password(for request: WorkspaceSSHPasswordRequest) async throws -> Data {
        calls += 1
        return Data("synthetic one-use password".utf8)
    }
    nonisolated func cancel(requestID: UUID) {}
}

/// The live first-use fixture answers only the one independently pinned hop,
/// never the unverified target. It checks both authentication method paths
/// carry the store-issued probe scope all the way to the real prompt boundary.
private actor SSHJumpProbePrompt: WorkspaceSSHPasswordPrompting, WorkspaceSSHKeyboardInteractivePrompting {
    let workspaceID: UUID, revision: UUID, port: UInt16
    let hostKey: WorkspaceDocument.HostKey
    private(set) var passwordCalls = 0, interactiveCalls = 0
    init(workspaceID: UUID, revision: UUID, port: UInt16, hostKey: WorkspaceDocument.HostKey) {
        self.workspaceID = workspaceID; self.revision = revision; self.port = port; self.hostKey = hostKey
    }
    private func validate(workspaceID: UUID, revision: UUID, routeID: String, host: String, port: UInt16,
        user: String, key: WorkspaceDocument.HostKey, transit: String?, probe: WorkspaceHostKeyProbe?) throws {
        guard workspaceID == self.workspaceID, revision == self.revision, routeID == "hop-0",
              host == "127.0.0.1", port == self.port, user == "operator", key == hostKey,
              transit == "route", probe?.workspaceID == workspaceID, probe?.expectedRevision == revision,
              probe?.routeID == "route" else { throw SSHAuthenticationError.denied }
    }
    func password(for request: WorkspaceSSHPasswordRequest) async throws -> Data {
        let a = request.authorization
        try validate(workspaceID: a.workspaceID, revision: a.workspaceRevision, routeID: a.routeID,
            host: a.host, port: a.port, user: a.user, key: a.presentedHostKey,
            transit: a.transitForRouteID, probe: a.hostKeyProbe)
        guard passwordCalls == 0 else { throw SSHAuthenticationError.denied }
        passwordCalls += 1
        return Data("synthetic jump password".utf8)
    }
    func responses(for request: WorkspaceSSHKeyboardInteractiveRequest) async throws -> [Data] {
        let a = request.authorization
        try validate(workspaceID: a.workspaceID, revision: a.workspaceRevision, routeID: a.routeID,
            host: a.host, port: a.port, user: a.user, key: a.presentedHostKey,
            transit: a.transitForRouteID, probe: a.hostKeyProbe)
        guard interactiveCalls == 0, request.challenge.round == 1,
              request.challenge.name == "Jump verification", request.challenge.instruction == "Enter the one-time code.",
              request.challenge.prompts.map(\.text) == ["One-time code:"],
              request.challenge.prompts.map(\.echo) == [false] else { throw SSHAuthenticationError.invalidChallenge }
        interactiveCalls += 1
        return [Data("654321".utf8)]
    }
    nonisolated func cancel(requestID: UUID) {}
}

@MainActor
final class WorkspacePasswordAuthenticationTests: XCTestCase {
    private func fixture() async throws -> SSHWorkspaceTestFixture {
        try await .make { workspace in
            var routes = workspace["routes"] as! [[String: Any]]
            routes[0]["authentication_methods"] = ["password"]
            routes[0]["credential_refs"] = [] as [String]
            workspace["routes"] = routes
        }
    }
    private func authority(_ f: SSHWorkspaceTestFixture, transport: UUID,
                           prompt: WorkspaceTestPasswordPrompt) -> WorkspaceNativeSSHPasswordAuthentication {
        .init(broker: f.broker, prompter: prompt, workspaceID: f.installed.id, revision: f.installed.revision,
              routeID: "route", transportID: transport, endpoint: f.endpoint)
    }
    private func refuse(_ body: () async throws -> Void, file: StaticString = #filePath, line: UInt = #line) async {
        do { try await body(); XCTFail("Password authority should have been refused", file: file, line: line) } catch {}
    }

    func testActualPeerAndConfiguredMethodMustMatchBeforeAnyPasswordPrompt() async throws {
        let f = try await fixture(), transport = UUID(), prompt = WorkspaceTestPasswordPrompt()
        let other = try await SSHWorkspaceTestFixture.make(seed: Data(repeating: 23, count: 32))
        let peers = [f.peer(transport: UUID()), f.peer(transport: transport, endpoint: try NativeSSHEndpoint(host: "other.invalid", port: 22)),
                     f.peer(transport: transport, hostKey: other.hostBlob), f.peer(transport: transport, cipher: "aes128-cbc")]
        for peer in peers {
            let authority = authority(f, transport: transport, prompt: prompt)
            await refuse { _ = try await authority.account(for: peer) }
        }
        let keyOnly = try await SSHWorkspaceTestFixture.make()
        await refuse { _ = try await self.authority(keyOnly, transport: transport, prompt: prompt).account(for: keyOnly.peer(transport: transport)) }
        let calls = await prompt.calls
        XCTAssertEqual(calls, 0)
        XCTAssertEqual(f.vault.counts.reads, 0); XCTAssertEqual(f.vault.counts.signatures, 0)
    }

    func testPasswordPromptIsSingleUseAndCannotSwitchPeerOrAccount() async throws {
        let f = try await fixture(), transport = UUID(), prompt = WorkspaceTestPasswordPrompt()
        let authority = authority(f, transport: transport, prompt: prompt), peer = f.peer(transport: transport)
        let account = try await authority.account(for: peer)
        XCTAssertEqual(account.user, "operator")
        await refuse { try await authority.authenticationCompleted() }
        await refuse { _ = try await authority.password(for: NativeSSHPasswordAccount(user: "another"), peer: peer) }
        await refuse { _ = try await authority.password(for: account, peer: f.peer(transport: UUID())) }
        let password = try await authority.password(for: account, peer: peer)
        XCTAssertEqual(password, Data("synthetic one-use password".utf8))
        await refuse { _ = try await authority.password(for: account, peer: peer) }
        await refuse { try await authority.validateCurrent() }
        try await authority.validate(peer: peer, account: account)
        try await authority.authenticationCompleted()
        try await authority.validateCurrent()
        let calls = await prompt.calls
        XCTAssertEqual(calls, 1)
        XCTAssertEqual(f.vault.counts.reads, 0); XCTAssertEqual(f.vault.counts.signatures, 0)
    }

    func testPendingPasswordCannotCrossInactivityOrNativeSuccessPublicationRace() async throws {
        for supplied in [false, true] {
            let f = try await fixture(), transport = UUID(), prompt = WorkspaceTestPasswordPrompt()
            let authority = authority(f, transport: transport, prompt: prompt), peer = f.peer(transport: transport)
            let account = try await authority.account(for: peer)
            if supplied { _ = try await authority.password(for: account, peer: peer) }
            await f.broker.setPasswordForeground(false)
            await f.broker.setPasswordForeground(true)
            await refuse { try await authority.validate(peer: peer, account: account) }
            await refuse { try await authority.authenticationCompleted() }
            if !supplied { await refuse { _ = try await authority.password(for: account, peer: peer) } }
        }
    }

    func testCompletedPasswordLoginRetainsLivePolicyWithoutRetainingPromptPermission() async throws {
        let f = try await fixture(), transport = UUID(), prompt = WorkspaceTestPasswordPrompt()
        let authority = authority(f, transport: transport, prompt: prompt), peer = f.peer(transport: transport)
        let account = try await authority.account(for: peer)
        _ = try await authority.password(for: account, peer: peer)
        try await authority.authenticationCompleted()
        await f.broker.setPasswordForeground(false)
        try await authority.validateCurrent()
        await refuse { _ = try await authority.password(for: account, peer: peer) }
        try await f.store.revokeHostLocally(workspaceID: f.installed.id, trustID: "trust", key: f.host)
        await refuse { try await authority.validateCurrent() }
    }

    func testPasswordFactoryWithoutPromptOwnerRefusesBeforeDialing() async throws {
        let f = try await fixture(), activity = WorkspaceNetworkActivity()
        await refuse {
            _ = try await WorkspaceNativeSSHConnection.connect(workspaceID: f.installed.id,
                expectedRevision: f.installed.revision, machineID: "machine", routeID: "route",
                authentication: .password, confirmedByUser: true, store: f.store, broker: f.broker,
                networkActivity: activity, connectionTimeout: .milliseconds(1))
        }
        XCTAssertEqual(activity.accounting().connections, 0)
        XCTAssertEqual(f.vault.counts.reads, 0); XCTAssertEqual(f.vault.counts.signatures, 0)
    }
}

final class SSHWorkspaceTestPersistence: WorkspacePersistence, @unchecked Sendable {
    private let lock = NSRecursiveLock()
    private var slots: [WorkspaceStorageSlot: Data] = [:]
    func withExclusiveAccess<T>(_ body: () throws -> T) throws -> T {
        lock.lock(); defer { lock.unlock() }; return try body()
    }
    func read(_ slot: WorkspaceStorageSlot, limit: Int) throws -> Data? {
        try withExclusiveAccess {
            if let bytes = slots[slot], bytes.count > limit { throw FTError.storage }
            return slots[slot]
        }
    }
    func write(_ data: Data, to slot: WorkspaceStorageSlot) throws { try withExclusiveAccess { slots[slot] = data } }
    func removeJournal() throws { try withExclusiveAccess { slots[.journal] = nil } }
}

final class SSHWorkspaceTestVault: WorkspaceCredentialVault, WorkspaceSSHSigning, @unchecked Sendable {
    private let lock = NSLock()
    private var items: [String: (Data, String)] = [:]
    private var reads = 0, signatures = 0
    var counts: (reads: Int, signatures: Int) { lock.lock(); defer { lock.unlock() }; return (reads, signatures) }
    func create(account: String, privateContainer: Data, fingerprint: String) throws {
        lock.lock(); defer { lock.unlock() }
        guard items[account] == nil else { throw FTError.storage }
        items[account] = (privateContainer, fingerprint)
    }
    func fingerprint(account: String) throws -> String? { lock.lock(); defer { lock.unlock() }; return items[account]?.1 }
    func remove(account: String) throws { lock.lock(); defer { lock.unlock() }; items[account] = nil }
    private func material(_ authorization: WorkspaceSSHAuthorization, signing: Bool) throws -> Data {
        lock.lock(); defer { lock.unlock() }
        guard let item = items[authorization.account], item.1 == authorization.fingerprint else { throw SSHAuthenticationError.denied }
        if signing { signatures += 1 } else { reads += 1 }
        return item.0
    }
    func publicIdentity(requestID: UUID, authorization: WorkspaceSSHAuthorization) async throws -> Data {
        try SSHUserAuthenticationSigner.publicIdentity(privateContainer: material(authorization, signing: false)).blob
    }
    func sign(requestID: UUID, authorization: WorkspaceSSHAuthorization, challenge: SSHUserAuthenticationChallenge) async throws -> Data {
        try SSHUserAuthenticationSigner.sign(challenge, privateContainer: material(authorization, signing: true))
    }
    func cancel(requestID: UUID) {}
}

/// Pauses the actual selected route's signing operation; by default this is
/// the destination after the outer hop has authenticated. It never substitutes
/// a signature or transport decision.
private actor SSHJumpPausedSigner: WorkspaceSSHSigning {
    let base: SSHWorkspaceTestVault
    let pauseRouteID: String?
    private var pending: (UUID, CheckedContinuation<Void, Error>)?
    var isPaused: Bool { pending != nil }
    init(_ base: SSHWorkspaceTestVault, pauseRouteID: String? = nil) {
        self.base = base; self.pauseRouteID = pauseRouteID
    }
    func publicIdentity(requestID: UUID, authorization: WorkspaceSSHAuthorization) async throws -> Data {
        try await base.publicIdentity(requestID: requestID, authorization: authorization)
    }
    func sign(requestID: UUID, authorization: WorkspaceSSHAuthorization, challenge: SSHUserAuthenticationChallenge) async throws -> Data {
        try Task.checkCancellation()
        if pauseRouteID.map({ authorization.routeID == $0 }) ?? (authorization.transitForRouteID == nil) {
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
                pending = (requestID, continuation)
            }
            try Task.checkCancellation()
        }
        return try await base.sign(requestID: requestID, authorization: authorization, challenge: challenge)
    }
    nonisolated func cancel(requestID: UUID) { Task { await cancelPending(requestID) } }
    private func cancelPending(_ id: UUID) {
        guard let retained = pending, retained.0 == id else { return }
        pending = nil; retained.1.resume(throwing: CancellationError())
    }
    func release() {
        let retained = pending; pending = nil; retained?.1.resume()
    }
}

struct SSHWorkspaceTestFixture: Sendable {
    let store: WorkspaceStore, broker: SSHAuthenticationBroker, vault: SSHWorkspaceTestVault
    let installed: InstalledWorkspace, archive: AirGapArchive, publicBlob: Data, hostBlob: Data, host: WorkspaceDocument.HostKey
    let endpoint: NativeSSHEndpoint

    @MainActor static func make(hostname: String = "localhost", port: UInt16 = 22, hostBlob: Data? = nil,
                     routeMode: String = "direct_ssh",
                     primaryKey: PrivateKeyRecord? = nil,
                     additionalKeys: [PrivateKeyRecord] = [],
                     seed: Data = Data(0..<32), persistence: any WorkspacePersistence = SSHWorkspaceTestPersistence(),
                     mutate: (inout [String: Any]) -> Void = { _ in }) async throws -> Self {
        let crypto = SSHWorkspaceTestCryptography()
        let key = try crypto.ed25519PublicKey(seed: seed)
        func field(_ bytes: Data) -> Data {
            var length = UInt32(bytes.count).bigEndian
            return withUnsafeBytes(of: &length) { Data($0) } + bytes
        }
        let blob = field(Data("ssh-ed25519".utf8)) + field(key)
        var part = Data([1, 2, 3, 4, 1, 2, 3, 4]) + field(Data("ssh-ed25519".utf8)) + field(key) + field(seed + key) + field(Data())
        var pad: UInt8 = 1
        while !part.count.isMultiple(of: 8) { part.append(pad); pad += 1 }
        let container = Data("openssh-key-v1\0".utf8) + field(Data("none".utf8)) + field(Data("none".utf8)) + field(Data())
            + Data([0, 0, 0, 1]) + field(blob) + field(part)
        let record = primaryKey ?? PrivateKeyRecord(credentialID: "key", container: container, publicBlob: blob)
        guard record.credentialID == "key" else { throw SSHAuthenticationError.identityMismatch }
        let identity = try SSHPublicIdentity(blob: record.publicBlob)
        let peerIdentity = try SSHPublicIdentity(blob: hostBlob ?? blob)
        let theme: [String: Any] = ["id": "theme", "name": "Test", "foreground": "#FFFFFF", "background": "#10223C", "accent": "#3B82F6",
            "ansi": Array(repeating: "#123456", count: 16), "cursor_foreground": "#000000", "cursor_background": "#FFFFFF",
            "cursor_border": "#FFFFFF", "selection_foreground": "#FFFFFF", "selection_background": "#345D91"]
        var route: [String: Any] = ["id": "route", "mode": routeMode, "host": hostname, "port": Int(port), "user": "operator",
            "credential_refs": ["key"], "authentication_methods": ["publickey"], "host_trust_ref": "trust", "jump_routes": []]
        if routeMode == "frankenterm_mux" { route["attach_policy"] = "existing_only" }
        else { route["session_creation"] = "on_select" }
        var workspace: [String: Any] = [
            "id": "work", "name": "Synthetic", "groups": [["id": "group", "name": "Test", "machine_order": ["machine"], "auto_connect": true]],
            "machines": [["id": "machine", "name": "Test", "theme_ref": "theme", "route_refs": ["route"], "preferred_route_ref": "route", "auto_connect": true]],
            "routes": [route],
            "credentials": [["id": "key", "algorithm": identity.algorithm, "public_fingerprint": identity.fingerprint,
                "requirement": "matching_private_key", "private_material": "not_included"]],
            "host_trust": [["id": "trust", "host": hostname, "port": Int(port), "revoked_keys": [],
                "pins": [["algorithm": peerIdentity.algorithm, "fingerprint": peerIdentity.fingerprint]]]],
            "themes": [theme], "preferences": ["initial_machine_ref": "machine", "initial_group_ref": "group", "connect_on_open": true]]
        mutate(&workspace)
        let manifest = try JSONSerialization.data(withJSONObject: ["format": "ftworkspace", "version": 1, "bundle_id": "bundle",
            "source": ["exporter_id": "test"], "required_capabilities": [], "workspace": workspace], options: [.sortedKeys])
        let archive = try AirGapArchive(workspace: WorkspaceDocument(data: manifest),
            keys: [record] + additionalKeys, using: crypto)
        let vault = SSHWorkspaceTestVault(), store = WorkspaceStore(persistence: persistence, vault: vault)
        let installed = try await store.install(archive, envelopeDigest: Data(repeating: 1, count: 32),
            expectedRevision: nil, sourceAndContentsConfirmed: true).workspace
        let broker = SSHAuthenticationBroker(store: store, signer: vault, support: WorkspaceNativeSSHAuthentication.routeSupport)
        await broker.resume()
        return .init(store: store, broker: broker, vault: vault, installed: installed, archive: archive, publicBlob: record.publicBlob,
            hostBlob: peerIdentity.blob,
            host: try WorkspaceDocument.HostKey(algorithm: peerIdentity.algorithm, fingerprint: peerIdentity.fingerprint),
            endpoint: try NativeSSHEndpoint(host: hostname, port: port))
    }

    func peer(transport: UUID, endpoint: NativeSSHEndpoint? = nil, hostKey: Data? = nil, cipher: String = "aes256-ctr",
              signature: String? = nil) -> NativeSSHPeer {
        .init(transportID: transport, endpoint: endpoint ?? self.endpoint, hostKey: hostKey ?? hostBlob,
            keyExchange: "curve25519-sha256", hostSignature: signature ?? (host.algorithm == "ssh-rsa" ? "rsa-sha2-512" : host.algorithm),
            outboundCipher: cipher, inboundCipher: cipher,
            outboundMAC: "hmac-sha2-256-etm@openssh.com", inboundMAC: "hmac-sha2-256-etm@openssh.com",
            outboundCompression: "none", inboundCompression: "none")
    }
    func authority(transport: UUID) -> WorkspaceNativeSSHAuthentication {
        .init(broker: broker, workspaceID: installed.id, revision: installed.revision, routeID: "route", credentialID: "key",
              transportID: transport, endpoint: endpoint)
    }
}

private actor SSHWorkspaceTerminalProbe: TerminalSessionConsumer {
    let identity: TerminalConnectionIdentity
    private var prepared: TerminalConnectionIdentity?
    private var output = Data()
    private var eof = false
    private var resized: TerminalSessionGeometry?
    init(identity: TerminalConnectionIdentity) { self.identity = identity }
    // The test supplies the app-owned durability boundary, without claiming a
    // memory record proves physical-device persistence or a real terminal core.
    func prepare(_ identity: TerminalConnectionIdentity, fail: Bool) throws {
        guard identity == self.identity, prepared == nil else { throw TerminalInputError.stale }
        if fail { throw FTError.storage }
        prepared = identity
    }
    func receive(_ update: TerminalSessionUpdate, source: TerminalSource) throws {
        guard prepared == identity, source.identity == identity, update.output.count <= 16_384,
              output.count + update.output.count <= 65_536 else { throw TerminalInputError.stale }
        output += update.output; eof = eof || update.endOfOutput; resized = update.resized ?? resized
    }
    func receive(_ outcomes: [TerminalInputOutcome], source: TerminalSource) throws {
        guard prepared == identity, source.identity == identity, outcomes.count <= 64,
              outcomes.allSatisfy({ $0.receipt.source == source }) else { throw TerminalInputError.stale }
    }
    func summary() -> (TerminalConnectionIdentity?, Data, Bool, TerminalSessionGeometry?) {
        (prepared, output, eof, resized)
    }
}

@MainActor
final class WorkspaceAuthenticationTests: XCTestCase {
    /// Independent ssh-keygen/OpenSSL fixtures shared with the source-import
    /// suite. No generated test private identity should ever be authorized.
    private struct RSAFixtures: Decodable {
        struct Key: Decodable {
            let bits: Int
            let clearPEM, fingerprint: String
            let signatures, signedData: [String: String]
        }
        let keys: [Key]
        static func load() throws -> Self {
            var root = URL(fileURLWithPath: #filePath)
            for _ in 0..<6 { root.deleteLastPathComponent() }
            let fixture = Bundle(for: WorkspaceAuthenticationTests.self).url(forResource: "rsa-source-keys", withExtension: "json")
                ?? root.appendingPathComponent("fixtures/ios-airgap/rsa-source-keys.json")
            return try JSONDecoder().decode(Self.self, from: Data(contentsOf: fixture))
        }
    }

    private func refuse(_ body: () async throws -> Void, file: StaticString = #filePath, line: UInt = #line) async {
        do { try await body(); XCTFail("Authority should have been refused", file: file, line: line) } catch {}
    }
    private func signed(_ fixture: SSHWorkspaceTestFixture, transport: UUID, hostSignature: String? = nil) async throws -> (WorkspaceNativeSSHAuthentication, NativeSSHPeer, NativeSSHIdentity) {
        let authority = fixture.authority(transport: transport), peer = fixture.peer(transport: transport, signature: hostSignature)
        let identity = try await authority.identity(for: peer)
        let typed = try SSHUserAuthenticationChallenge(sessionIdentifier: Data(repeating: 7, count: 32), user: "operator", publicBlob: identity.publicKey)
        let challenge = try NativeSSHChallenge(bytes: typed.signedData, transportID: transport, identity: identity)
        let signature = try await authority.signature(for: challenge, peer: peer)
        // Verify the actual broker signature independently of its production
        // SSH blob packaging, over the exact driver-provided RFC 4252 preimage.
        let payload = signature.suffix(64)
        let publicKey = try Curve25519.Signing.PublicKey(rawRepresentation: fixture.publicBlob.suffix(32))
        XCTAssertTrue(publicKey.isValidSignature(payload, for: typed.signedData))
        try await authority.validate(peer: peer, identity: identity)
        try await authority.validateCurrent()
        return (authority, peer, identity)
    }

    func testImportedIdentityAuthenticatesExactRouteAndSession() async throws {
        let f = try await SSHWorkspaceTestFixture.make(), transport = UUID()
        let (authority, peer, identity) = try await signed(f, transport: transport)
        XCTAssertEqual(identity.publicKey, f.publicBlob)
        XCTAssertEqual(f.vault.counts.reads, 1); XCTAssertEqual(f.vault.counts.signatures, 1)
        XCTAssertTrue(f.installed.connectLater)
        await refuse { _ = try await authority.identity(for: peer) }
        let typed = try SSHUserAuthenticationChallenge(sessionIdentifier: Data(repeating: 7, count: 32), user: identity.user, publicBlob: identity.publicKey)
        let replay = try NativeSSHChallenge(bytes: typed.signedData, transportID: transport, identity: identity)
        await refuse { _ = try await authority.signature(for: replay, peer: peer) }
    }

    func testSelectedIdentityRevalidatesBeforeOfferWithoutGrantingEstablishedAccess() async throws {
        for replace in [false, true] {
            let f = try await SSHWorkspaceTestFixture.make(), transport = UUID()
            let authority = f.authority(transport: transport), peer = f.peer(transport: transport)
            let identity = try await authority.identity(for: peer)
            try await authority.validateForAuthentication(peer: peer, identity: identity)
            await refuse { try await authority.validate(peer: peer, identity: identity) }
            await refuse { try await authority.validateCurrent() }
            if replace {
                let archive = try AirGapArchive(workspace: f.archive.workspace.reissuingBundle(id: "before-offer-replacement"),
                    keys: [], using: SSHWorkspaceTestCryptography())
                _ = try await f.store.install(archive, envelopeDigest: Data(repeating: 3, count: 32),
                    expectedRevision: f.installed.revision, sourceAndContentsConfirmed: true,
                    securityChangesConfirmed: true, associateWithExistingWorkspace: true)
            } else {
                try await f.store.revokeLocally(fingerprint: f.archive.workspace.credentials[0].fingerprint)
            }
            await refuse { try await authority.validateForAuthentication(peer: peer, identity: identity) }
            XCTAssertEqual(f.vault.counts.reads, 1)
            XCTAssertEqual(f.vault.counts.signatures, 0)
        }
    }

    func testSigningInFlightCannotBorrowSelectedAdmissionValidation() async throws {
        let f = try await SSHWorkspaceTestFixture.make(), transport = UUID()
        let signer = SSHJumpPausedSigner(f.vault)
        let broker = SSHAuthenticationBroker(store: f.store, signer: signer, support: WorkspaceNativeSSHAuthentication.routeSupport)
        await broker.resume()
        let authority = WorkspaceNativeSSHAuthentication(broker: broker, workspaceID: f.installed.id,
            revision: f.installed.revision, routeID: "route", credentialID: "key", transportID: transport, endpoint: f.endpoint)
        let peer = f.peer(transport: transport), identity = try await authority.identity(for: peer)
        let typed = try SSHUserAuthenticationChallenge(sessionIdentifier: Data(repeating: 7, count: 32),
            user: identity.user, publicBlob: identity.publicKey)
        let challenge = try NativeSSHChallenge(bytes: typed.signedData, transportID: transport, identity: identity)
        let signing = Task { try await authority.signature(for: challenge, peer: peer) }
        let deadline = ContinuousClock.now + .seconds(5)
        while !(await signer.isPaused), ContinuousClock.now < deadline { try await Task.sleep(for: .milliseconds(1)) }
        guard await signer.isPaused else {
            signing.cancel(); _ = try? await signing.value
            return XCTFail("The protected signer did not reach the controlled wait")
        }
        await refuse { try await authority.validateForAuthentication(peer: peer, identity: identity) }
        await refuse { try await authority.validate(peer: peer, identity: identity) }
        await signer.release()
        _ = try await signing.value
        try await authority.validateForAuthentication(peer: peer, identity: identity)
        try await authority.validateCurrent()
        XCTAssertEqual(f.vault.counts.signatures, 1)
    }

    func testImportedRSACredentialsSignBothSHA2AlgorithmsWithIndependentExactVectors() async throws {
        let fixtures = try RSAFixtures.load()
        XCTAssertEqual(Set(fixtures.keys.map(\.bits)), [2048, 4096, 8192])
        for fixture in fixtures.keys {
            let key = try PrivateKeyRecord.fromPEM(Data(fixture.clearPEM.utf8), credentialID: "key",
                                                   using: SSHWorkspaceTestCryptography())
            for algorithm in ["rsa-sha2-256", "rsa-sha2-512"] {
                let f = try await SSHWorkspaceTestFixture.make(primaryKey: key), transport = UUID()
                let authority = f.authority(transport: transport), peer = f.peer(transport: transport)
                let identity = try await authority.identity(for: peer)
                let typed = try SSHUserAuthenticationChallenge(sessionIdentifier: Data(0..<32), user: "operator",
                    publicBlob: identity.publicKey, signatureAlgorithm: algorithm)
                XCTAssertEqual(typed.signedData, try Data(ftHex: XCTUnwrap(fixture.signedData[algorithm])))
                let challenge = try NativeSSHChallenge(bytes: typed.signedData, transportID: transport, identity: identity)
                let actual = try await authority.signature(for: challenge, peer: peer)
                let expectedPayload = try Data(ftHex: XCTUnwrap(fixture.signatures[algorithm]))
                let expected = SSHUserAuthenticationChallenge.string(Data(algorithm.utf8))
                    + SSHUserAuthenticationChallenge.string(expectedPayload)
                XCTAssertEqual(actual, expected, "The exact imported key must sign the negotiated hash's exact SSH preimage")
                XCTAssertEqual(expectedPayload.count, fixture.bits / 8)
                XCTAssertEqual(typed.fingerprint, fixture.fingerprint)
                XCTAssertEqual(typed.publicKeyAlgorithm, "ssh-rsa")
                try await authority.validate(peer: peer, identity: identity)
                try await authority.validateCurrent()
                XCTAssertEqual(f.vault.counts.reads, 1)
                XCTAssertEqual(f.vault.counts.signatures, 1)
                await refuse { _ = try await authority.signature(for: challenge, peer: peer) }
                try await f.store.revokeLocally(fingerprint: fixture.fingerprint)
                await refuse { try await authority.validateCurrent() }
            }
        }
    }

    func testRSABrokerRefusesMissingLegacyAndForeignAlgorithmsBeforeSigning() async throws {
        let fixture = try XCTUnwrap(RSAFixtures.load().keys.first)
        let key = try PrivateKeyRecord.fromPEM(Data(fixture.clearPEM.utf8), credentialID: "key",
                                               using: SSHWorkspaceTestCryptography())
        let f = try await SSHWorkspaceTestFixture.make(primaryKey: key)
        for algorithm: String? in [nil, "ssh-rsa", "rsa-sha2-384", "rsa-sha2-512-cert-v01@openssh.com", "ssh-ed25519"] {
            await refuse {
                _ = try await f.broker.prepare(workspaceID: f.installed.id, expectedRevision: f.installed.revision,
                    routeID: "route", credentialID: "key", presentedHostKey: f.host, transportID: UUID(),
                    sessionIdentifier: Data(0..<32), publicBlob: key.publicBlob, signatureAlgorithm: algorithm)
            }
        }
        XCTAssertEqual(f.vault.counts.reads, 0)
        XCTAssertEqual(f.vault.counts.signatures, 0)
        // Rejected requests release the exact broker reservation; a subsequent
        // explicitly negotiated SHA-2 challenge can still be approved once.
        let request = try await f.broker.prepare(workspaceID: f.installed.id, expectedRevision: f.installed.revision,
            routeID: "route", credentialID: "key", presentedHostKey: f.host, transportID: UUID(),
            sessionIdentifier: Data(0..<32), publicBlob: key.publicBlob, signatureAlgorithm: "rsa-sha2-512")
        let signature = try await f.broker.confirm(requestID: request.id)
        XCTAssertEqual(signature.algorithm, "rsa-sha2-512")
        XCTAssertEqual(signature.authorization.algorithm, "ssh-rsa")
        XCTAssertEqual(signature.publicBlob, key.publicBlob)
        XCTAssertEqual(f.vault.counts.signatures, 1)
    }

    func testExplicitMuxRouteAuthenticatesWithoutChangingItsAttachmentPolicy() async throws {
        let f = try await SSHWorkspaceTestFixture.make(routeMode: "frankenterm_mux"), transport = UUID()
        let (authority, peer, identity) = try await signed(f, transport: transport)
        let authorization = try await f.broker.authorization(workspaceID: f.installed.id,
            expectedRevision: f.installed.revision, routeID: "route", credentialID: "key", presentedHostKey: f.host)
        XCTAssertEqual(authorization.routeMode, "frankenterm_mux")
        XCTAssertEqual(identity.publicKey, f.publicBlob)
        let saved = try await f.store.load().first?.document()
        let route = try XCTUnwrap(saved?.routes.first)
        XCTAssertEqual(route.mode, "frankenterm_mux")
        XCTAssertEqual(route.attachPolicy, "existing_only")
        XCTAssertNil(route.sessionCreation)
        XCTAssertTrue(f.installed.connectLater)
        XCTAssertEqual(f.vault.counts.reads, 1); XCTAssertEqual(f.vault.counts.signatures, 1)
        // Enabling the route's existing transport must not bypass the ordinary
        // revocation/revalidation boundary after a successful signature.
        try await f.store.revokeHostLocally(workspaceID: f.installed.id, trustID: "trust", key: f.host)
        await refuse { try await authority.validate(peer: peer, identity: identity) }
        await refuse { try await authority.validateCurrent() }
    }

    /// A bounded structural host fixture; the real SSH lane supplies independently
    /// generated RSA private keys and verifies their exchange signatures.
    private func rsaHostBlob() -> Data {
        var blob = Data([0, 0, 0, 7]) + Data("ssh-rsa".utf8)
        blob += Data([0, 0, 0, 3, 1, 0, 1])
        blob += Data([0, 0, 1, 1, 0]) + Data(repeating: 0xA5, count: 256)
        return blob
    }

    func testRSAHostSignaturesKeepHostIdentitySeparateFromTheUserCredential() async throws {
        XCTAssertTrue(WorkspaceNativeSSHAuthentication.routeSupport.hostKeyAlgorithms.contains("ssh-rsa"))
        XCTAssertTrue(WorkspaceNativeSSHAuthentication.routeSupport.credentialAlgorithms.contains("ssh-rsa"))
        for signature in ["rsa-sha2-256", "rsa-sha2-512"] {
            let f = try await SSHWorkspaceTestFixture.make(hostBlob: rsaHostBlob()), transport = UUID()
            let (_, peer, identity) = try await signed(f, transport: transport, hostSignature: signature)
            let authorization = try await f.broker.authorization(workspaceID: f.installed.id,
                expectedRevision: f.installed.revision, routeID: "route", credentialID: "key", presentedHostKey: f.host)
            XCTAssertEqual(peer.hostSignature, signature)
            XCTAssertEqual(authorization.presentedHostKey.algorithm, "ssh-rsa")
            XCTAssertEqual(authorization.presentedHostKey.fingerprint, f.host.fingerprint)
            XCTAssertEqual(authorization.algorithm, "ssh-ed25519")
            XCTAssertEqual(identity.publicKey, f.publicBlob)
            XCTAssertEqual(f.vault.counts.reads, 1); XCTAssertEqual(f.vault.counts.signatures, 1)
        }
    }

    func testRSAHostSHA1WrongSignaturePinMismatchAndRevocationFailBeforeKeyRead() async throws {
        for signature in ["ssh-rsa", "ssh-ed25519", "rsa-sha2-512-cert-v01@openssh.com"] {
            let f = try await SSHWorkspaceTestFixture.make(hostBlob: rsaHostBlob()), transport = UUID()
            let authority = f.authority(transport: transport), peer = f.peer(transport: transport, signature: signature)
            await refuse { _ = try await authority.identity(for: peer) }
            XCTAssertEqual(f.vault.counts.reads, 0); XCTAssertEqual(f.vault.counts.signatures, 0)
        }
        for revoked in [false, true] {
            let f = try await SSHWorkspaceTestFixture.make(hostBlob: rsaHostBlob()), transport = UUID()
            var host = f.hostBlob
            if revoked { try await f.store.revokeHostLocally(workspaceID: f.installed.id, trustID: "trust", key: f.host) }
            else { host[host.count - 1] ^= 2 }
            let authority = f.authority(transport: transport), peer = f.peer(transport: transport, hostKey: host)
            await refuse { _ = try await authority.identity(for: peer) }
            XCTAssertEqual(f.vault.counts.reads, 0); XCTAssertEqual(f.vault.counts.signatures, 0)
        }
    }

    func testMuxRouteSignsInLikeADirectOne() async throws {
        let f = try await SSHWorkspaceTestFixture.make { workspace in
            var routes = workspace["routes"] as! [[String: Any]]
            routes[0]["mode"] = "frankenterm_mux"
            routes[0]["session_creation"] = nil
            routes[0]["attach_policy"] = "existing_only"
            workspace["routes"] = routes
        }
        let (_, _, identity) = try await signed(f, transport: UUID())
        XCTAssertEqual(identity.publicKey, f.publicBlob)
        XCTAssertEqual(f.vault.counts.signatures, 1)
    }

    func testWrongHostEndpointTransportAndMethodsFailBeforeKeyRead() async throws {
        let f = try await SSHWorkspaceTestFixture.make()
        var other = f.publicBlob; other[other.count - 1] ^= 1
        for variant in 0..<4 {
            let transport = UUID(), authority = f.authority(transport: transport)
            let peer = f.peer(transport: variant == 0 ? UUID() : transport,
                endpoint: variant == 1 ? try NativeSSHEndpoint(host: "elsewhere.invalid") : nil,
                hostKey: variant == 2 ? other : nil, cipher: variant == 3 ? "aes128-cbc" : "aes256-ctr")
            await refuse { _ = try await authority.identity(for: peer) }
        }
        XCTAssertEqual(f.vault.counts.reads, 0); XCTAssertEqual(f.vault.counts.signatures, 0)
    }

    func testRevocationReimportAndBackgroundRetireSuccessfulAuthentication() async throws {
        for variant in 0..<4 {
            let f = try await SSHWorkspaceTestFixture.make(), transport = UUID()
            let (authority, peer, identity) = try await signed(f, transport: transport)
            switch variant {
            case 0: try await f.store.revokeLocally(fingerprint: f.host.fingerprint)
            case 1: try await f.store.revokeHostLocally(workspaceID: f.installed.id, trustID: "trust", key: f.host)
            case 2: await f.broker.suspend(); await f.broker.resume()
            default:
                let replacement = try AirGapArchive(workspace: f.archive.workspace.reissuingBundle(id: "replacement"), keys: [], using: SSHWorkspaceTestCryptography())
                _ = try await f.store.install(replacement, envelopeDigest: Data(repeating: 3, count: 32),
                    expectedRevision: f.installed.revision, sourceAndContentsConfirmed: true,
                    securityChangesConfirmed: true, associateWithExistingWorkspace: true)
            }
            await refuse { try await authority.validate(peer: peer, identity: identity) }
            await refuse { try await authority.validateCurrent() }
        }
    }

    func testCancellationAndBackgroundBetweenOfferAndSignCannotPrompt() async throws {
        for background in [false, true] {
            let f = try await SSHWorkspaceTestFixture.make(), transport = UUID()
            let authority = f.authority(transport: transport), peer = f.peer(transport: transport)
            let identity = try await authority.identity(for: peer)
            let typed = try SSHUserAuthenticationChallenge(sessionIdentifier: Data(repeating: 5, count: 32), user: identity.user, publicBlob: identity.publicKey)
            let challenge = try NativeSSHChallenge(bytes: typed.signedData, transportID: transport, identity: identity)
            if background { await f.broker.suspend(); await f.broker.resume() }
            else { authority.cancel(transportID: transport) }
            await refuse { _ = try await authority.signature(for: challenge, peer: peer) }
            XCTAssertEqual(f.vault.counts.signatures, 0)
        }
    }

    func testCallerCancellationBeforeActorAdmissionCannotReadOrSign() async throws {
        let f = try await SSHWorkspaceTestFixture.make(), firstTransport = UUID()
        let first = f.authority(transport: firstTransport), firstPeer = f.peer(transport: firstTransport)
        // These tasks inherit this test's MainActor. Cancel before yielding it,
        // so no work has yet reached the adapter or protected broker.
        let lookup = Task { try await first.identity(for: firstPeer) }
        lookup.cancel()
        await refuse { _ = try await lookup.value }
        await refuse { _ = try await first.identity(for: firstPeer) }
        XCTAssertEqual(f.vault.counts.reads, 0)

        let transport = UUID(), authority = f.authority(transport: transport)
        let peer = f.peer(transport: transport), identity = try await authority.identity(for: peer)
        let typed = try SSHUserAuthenticationChallenge(sessionIdentifier: Data(repeating: 3, count: 32),
            user: identity.user, publicBlob: identity.publicKey)
        let challenge = try NativeSSHChallenge(bytes: typed.signedData, transportID: transport, identity: identity)
        let signing = Task { try await authority.signature(for: challenge, peer: peer) }
        signing.cancel()
        await refuse { _ = try await signing.value }
        await refuse { _ = try await authority.signature(for: challenge, peer: peer) }
        XCTAssertEqual(f.vault.counts.reads, 1)
        XCTAssertEqual(f.vault.counts.signatures, 0)
    }

    /// The companion Python harness supplies one independent loopback SSH server
    /// per scenario. Normal unit runs explicitly skip this optional native lane.
    func testLiveImportedWorkspaceAuthenticationAndPTY() async throws {
        let environment = ProcessInfo.processInfo.environment
        guard let rawPort = environment["FT_WORKSPACE_SSH_TEST_PORT"], let port = UInt16(rawPort),
              let rawHost = environment["FT_WORKSPACE_SSH_TEST_HOSTKEY"], let host = Data(base64Encoded: rawHost),
              let mode = environment["FT_WORKSPACE_SSH_TEST_MODE"] else {
            throw XCTSkip("Run Tests/Interop/test_workspace.py with the built XCTest bundle and native driver.")
        }
        if mode.hasPrefix("host-pin-jump-") {
            try await exerciseLiveJumpHostVerification(mode: mode, destinationPort: port,
                destinationHost: host, environment: environment)
            return
        }
        if mode.hasPrefix("jump-chain-") {
            try await exerciseLiveJumpChain(mode: mode, destinationPort: port, destinationHost: host, environment: environment)
            return
        }
        if mode.hasPrefix("jump-") {
            try await exerciseLiveJump(mode: mode, destinationPort: port, destinationHost: host, environment: environment)
            return
        }
        let firstHostVerification = ["host-pin", "host-pin-connect", "rsa-host-pin", "rsa-host-pin-connect"].contains(mode)
        let f = try await SSHWorkspaceTestFixture.make(port: port,
            hostBlob: ["wrong-host", "rsa-wrong-host"].contains(mode) ? nil : host,
            routeMode: mode.hasPrefix("mux-") ? "frankenterm_mux" : "direct_ssh") { workspace in
                if mode.hasPrefix("publickey-policy-") {
                    var routes = workspace["routes"] as! [[String: Any]]
                    routes[0]["pubkey_accepted_algorithms"] = mode == "publickey-policy-allowed"
                        ? ["ssh-ed25519"] : ["rsa-sha2-256"]
                    routes[0]["required_capabilities"] = [WorkspaceDocument.publicKeyAlgorithmPolicyCapability]
                    workspace["routes"] = routes
                }
                if firstHostVerification {
                    var trusts = workspace["host_trust"] as! [[String: Any]]
                    trusts[0]["pins"] = [] as [[String: Any]]
                    workspace["host_trust"] = trusts
                }
            }
        let expectedHostSignature = environment["FT_WORKSPACE_SSH_TEST_HOST_SIGNATURE"]
        if mode.hasPrefix("rsa-") {
            XCTAssertNotNil(expectedHostSignature)
            XCTAssertEqual(try SSHPublicIdentity(blob: host).algorithm, "ssh-rsa")
        }
        if firstHostVerification {
            let support = WorkspaceNativeSSHAuthentication.routeSupport
            let document = try await f.store.hostKeyVerificationDocument(workspaceID: f.installed.id,
                expectedRevision: f.installed.revision, routeID: "route", support: support)
            let route = try XCTUnwrap(document.routes.first), activity = WorkspaceNetworkActivity()
            XCTAssertTrue(try XCTUnwrap(document.hostTrust.first).pins.isEmpty)
            let result = await WorkspaceRouteProbe.run(route: route, document: document,
                timeout: .seconds(5), networkActivity: activity)
            XCTAssertNil(result.failure)
            XCTAssertEqual(result.hostKey, .pinMismatch)
            let observed = try XCTUnwrap(result.observedIdentity)
            // The harness supplies the independent server identity, rather
            // than deriving the expected fingerprint from the probe itself.
            XCTAssertEqual(observed.blob, host)
            XCTAssertEqual(observed.fingerprint, f.host.fingerprint)
            if let expectedHostSignature {
                XCTAssertEqual(result.peer?.hostSignature, expectedHostSignature)
            }
            XCTAssertEqual(f.vault.counts.reads, 0); XCTAssertEqual(f.vault.counts.signatures, 0)
            XCTAssertEqual(activity.accounting().connections, 0)
            let key = try WorkspaceDocument.HostKey(algorithm: observed.algorithm, fingerprint: observed.fingerprint)
            let review = try await f.store.reviewHostKeyPin(workspaceID: f.installed.id,
                expectedRevision: f.installed.revision, routeID: "route", key: key, support: support)
            let pinned = try await f.store.acceptHostKeyPin(review, confirmedByUser: true, support: support)
            XCTAssertNotEqual(pinned.revision, f.installed.revision)
            XCTAssertEqual(pinned.manifest, f.installed.manifest)
            XCTAssertEqual(pinned.envelopeDigest, f.installed.envelopeDigest)
            XCTAssertTrue(try XCTUnwrap(pinned.importedDocument().hostTrust.first).pins.isEmpty)
            XCTAssertEqual(try XCTUnwrap(pinned.document().hostTrust.first).pins, [f.host])
            XCTAssertTrue(pinned.connectLater)
            let decision = try await f.store.verifyHostKey(workspaceID: pinned.id, routeID: "route",
                presented: f.host, support: support)
            XCTAssertEqual(decision, .trustedPin)
            let states = try await f.store.routeReadiness(workspaceID: pinned.id, support: support)
            XCTAssertTrue(try XCTUnwrap(states.first).isLocallyReady)
            XCTAssertEqual(f.vault.counts.reads, 0); XCTAssertEqual(f.vault.counts.signatures, 0)
            if mode.hasSuffix("-connect") {
                // A separate, deliberate Connect uses the newly saved revision;
                // the fingerprint check itself never authorizes authentication.
                let approved = try await f.store.approveConnections(workspaceID: pinned.id,
                    expectedRevision: pinned.revision, confirmedByUser: true)
                XCTAssertFalse(approved.connectLater)
                let connection = try await WorkspaceNativeSSHConnection.connect(workspaceID: pinned.id,
                    expectedRevision: approved.revision, machineID: "machine", routeID: "route", credentialID: "key",
                    confirmedByUser: true, store: f.store, broker: f.broker, networkActivity: activity,
                    connectionTimeout: .seconds(5), authenticationTimeout: .seconds(5))
                await connection.close()
                XCTAssertEqual(f.vault.counts.reads, 1); XCTAssertEqual(f.vault.counts.signatures, 1)
                XCTAssertEqual(activity.accounting().connections, 0)
            }
            return
        }
        if mode == "rsa-probe" {
            let route = try XCTUnwrap(f.archive.workspace.routes.first), activity = WorkspaceNetworkActivity()
            let result = await WorkspaceRouteProbe.run(route: route, document: f.archive.workspace,
                timeout: .seconds(5), networkActivity: activity)
            XCTAssertNil(result.failure)
            XCTAssertEqual(result.hostKey, .trustedPin)
            let peer = try XCTUnwrap(result.peer)
            XCTAssertEqual(peer.hostKey, host)
            XCTAssertEqual(peer.hostSignature, try XCTUnwrap(expectedHostSignature))
            XCTAssertEqual(try SSHPublicIdentity(blob: peer.hostKey).fingerprint, f.host.fingerprint)
            XCTAssertEqual(f.vault.counts.reads, 0); XCTAssertEqual(f.vault.counts.signatures, 0)
            XCTAssertEqual(activity.accounting().connections, 0)
            return
        }
        if mode == "mux-owner-auth" || mode == "mux-revoked" {
            try await exerciseLiveMuxAuthentication(f, revoked: mode == "mux-revoked")
            return
        }
        if mode.hasPrefix("owner-") {
            try await exerciseLiveOwner(f, mode: mode)
            return
        }
        let session = try await NativeSSHConnector.connect(to: f.endpoint, timeout: .seconds(5))
        do {
            let authority = f.authority(transport: session.transportID)
            if mode == "revoked" || mode == "rsa-revoked" {
                try await f.store.revokeHostLocally(workspaceID: f.installed.id, trustID: "trust", key: f.host)
            }
            if ["wrong-host", "revoked", "rsa-wrong-host", "rsa-revoked", "rsa-sha1-only", "publickey-policy-denied"].contains(mode) {
                do {
                    _ = try await session.authenticate(using: authority, timeout: .seconds(5))
                    XCTFail("An untrusted host or prohibited credential algorithm must not authenticate")
                } catch {
                    if mode == "publickey-policy-denied" {
                        XCTAssertEqual(error as? SSHAuthenticationError, .denied)
                    }
                    if mode == "rsa-sha1-only" {
                        let failure = try XCTUnwrap(error as? NativeSSHError)
                        XCTAssertFalse(failure.isCredentialRefused)
                        XCTAssertFalse(failure.isUnreachable)
                    }
                }
                XCTAssertEqual(f.vault.counts.reads, 0); XCTAssertEqual(f.vault.counts.signatures, 0)
            } else {
                let peer = try await session.authenticate(using: authority, timeout: .seconds(5))
                if mode == "publickey-policy-allowed" {
                    XCTAssertTrue(NativeSSHSession.supportsPublicKeyAlgorithmPolicy)
                    let authorization = try await f.broker.authorization(workspaceID: f.installed.id,
                        expectedRevision: f.installed.revision, routeID: "route", credentialID: "key", presentedHostKey: f.host)
                    XCTAssertEqual(authorization.publicKeyAlgorithmPolicy.acceptedAlgorithms, ["ssh-ed25519"])
                }
                if mode == "rsa-success" {
                    XCTAssertEqual(peer.hostKey, host)
                    XCTAssertEqual(peer.hostSignature, try XCTUnwrap(expectedHostSignature))
                    XCTAssertEqual(f.host.algorithm, "ssh-rsa")
                    let authorization = try await f.broker.authorization(workspaceID: f.installed.id,
                        expectedRevision: f.installed.revision, routeID: "route", credentialID: "key", presentedHostKey: f.host)
                    XCTAssertEqual(authorization.presentedHostKey.algorithm, "ssh-rsa")
                    XCTAssertEqual(authorization.presentedHostKey.fingerprint, f.host.fingerprint)
                    XCTAssertEqual(authorization.algorithm, "ssh-ed25519")
                }
                XCTAssertEqual(f.vault.counts.reads, 1); XCTAssertEqual(f.vault.counts.signatures, 1)
                if mode == "revoke-before-shell" {
                    try await f.store.revokeLocally(fingerprint: f.archive.workspace.credentials[0].fingerprint)
                    await refuse { try await session.openShell(geometry: .init(columns: 80, rows: 24), timeout: .seconds(5)) }
                } else {
                    XCTAssertTrue(mode == "success" || mode == "rsa-success" || mode == "publickey-policy-allowed")
                    try await session.openShell(geometry: .init(columns: 80, rows: 24), timeout: .seconds(5))
                    let bytes = Data("Imported key → real SSH.\rEND-SESSION\r".utf8)
                    let admission = try await session.admit(bytes)
                    XCTAssertEqual(admission, .accepted(bytes.count))
                    var received = Data(), eof = false
                    let deadline = ContinuousClock.now + .seconds(5)
                    while !eof, ContinuousClock.now < deadline {
                        let event = try await session.service(timeout: .seconds(1))
                        received += event.output; eof = event.endOfOutput
                        XCTAssertLessThanOrEqual(received.count, 16384)
                    }
                    XCTAssertTrue(eof)
                    XCTAssertEqual(received, Data("ready\r\nstderr\r\n".utf8) + bytes)
                }
            }
            await session.close()
            let statistics = try await session.accounting()
            XCTAssertEqual(statistics.allocatedBytes, 0)
        } catch { await session.close(); throw error }
    }

    /// Probe the target behind real forwarding channels, with independent keys
    /// on every peer. The Python server observes that the target receives no
    /// account, authentication request or channel until a later explicit login.
    private func exerciseLiveJumpHostVerification(mode: String, destinationPort: UInt16,
        destinationHost: Data, environment: [String: String]) async throws {
        struct Hop: Decodable { let port: UInt16; let hostKey: String }
        let encoded = try XCTUnwrap(environment["FT_WORKSPACE_SSH_JUMP_CHAIN"]?.data(using: .utf8))
        let hops = try JSONDecoder().decode([Hop].self, from: encoded)
        XCTAssertTrue((1...3).contains(hops.count))
        let hostKeys = try hops.map { try XCTUnwrap(Data(base64Encoded: $0.hostKey)) }
        var keys: [PrivateKeyRecord] = []
        for index in hops.indices {
            let seed = Data((0..<32).map { UInt8((index + 1) * 32 + $0) })
            let independent = try await SSHWorkspaceTestFixture.make(seed: seed)
            let record = try XCTUnwrap(independent.archive.keys.first)
            keys.append(.init(credentialID: "hop-key-\(index)", container: record.container, publicBlob: record.publicBlob))
        }
        let identities = try keys.map { try SSHPublicIdentity(blob: $0.publicBlob) }
        let passwordHop = mode == "host-pin-jump-password", interactiveHop = mode == "host-pin-jump-interactive"
        let promptedHop = passwordHop || interactiveHop
        let pins = try hostKeys.enumerated().map { index, host in
            try SSHPublicIdentity(blob: mode == "host-pin-jump-wrong-hop" && index == hops.count - 1
                ? keys[index].publicBlob : host)
        }
        let f = try await SSHWorkspaceTestFixture.make(hostname: "target.internal.invalid", port: destinationPort,
            hostBlob: destinationHost, additionalKeys: keys) { workspace in
            var routes = workspace["routes"] as! [[String: Any]]
            let template = routes[0]
            routes[0]["jump_routes"] = hops.indices.map { "hop-\($0)" }
            var credentials = workspace["credentials"] as! [[String: Any]]
            var trusts = workspace["host_trust"] as! [[String: Any]]
            trusts[0]["pins"] = [] as [[String: Any]]
            for index in hops.indices {
                let host = index == 0 ? "127.0.0.1" : "target.internal.invalid"
                var hop = template
                hop["id"] = "hop-\(index)"; hop["mode"] = "frankenterm_mux"
                hop["host"] = host; hop["port"] = Int(hops[index].port)
                hop["host_trust_ref"] = "hop-trust-\(index)"; hop["jump_routes"] = [String]()
                hop["session_creation"] = nil; hop["attach_policy"] = "existing_only"
                hop["credential_refs"] = mode == "host-pin-jump-revoke-during-signature" && index == hops.count - 1
                    ? ["hop-key-\(index)", "key"] : ["hop-key-\(index)"]
                if promptedHop {
                    hop["credential_refs"] = [] as [String]
                    hop["authentication_methods"] = [passwordHop ? "password" : "keyboard-interactive"]
                }
                routes.append(hop)
                credentials.append(["id": "hop-key-\(index)", "algorithm": identities[index].algorithm,
                    "public_fingerprint": identities[index].fingerprint, "requirement": "matching_private_key",
                    "private_material": "not_included"])
                trusts.append(["id": "hop-trust-\(index)", "host": host, "port": Int(hops[index].port),
                    "revoked_keys": [], "pins": [["algorithm": pins[index].algorithm, "fingerprint": pins[index].fingerprint]]])
            }
            workspace["routes"] = routes; workspace["credentials"] = credentials; workspace["host_trust"] = trusts
        }
        XCTAssertEqual(Set(hostKeys + [destinationHost]).count, hops.count + 1)
        XCTAssertEqual(Set(keys.map(\.publicBlob) + [f.publicBlob]).count, hops.count + 1)
        let activity = WorkspaceNetworkActivity(), support = WorkspaceNativeSSHAuthentication.routeSupport
        let prompt = SSHJumpProbePrompt(workspaceID: f.installed.id, revision: f.installed.revision,
            port: hops[0].port, hostKey: try .init(algorithm: pins[0].algorithm, fingerprint: pins[0].fingerprint))

        // Ordinary connection authority still refuses this unverified target.
        // The probe must not obtain its special scope by weakening that check.
        await refuse {
            let owner = try await WorkspaceNativeSSHConnection.connect(workspaceID: f.installed.id,
                expectedRevision: f.installed.revision, machineID: "machine", routeID: "route", credentialID: "key",
                confirmedByUser: true, store: f.store, broker: f.broker, networkActivity: activity,
                connectionTimeout: .seconds(2), authenticationTimeout: .seconds(2))
            await owner.close()
        }
        XCTAssertEqual(f.vault.counts.reads, 0); XCTAssertEqual(f.vault.counts.signatures, 0)
        XCTAssertEqual(activity.accounting().connections, 0)

        let unconfirmed = await WorkspaceRouteProbe.run(workspaceID: f.installed.id,
            expectedRevision: f.installed.revision, routeID: "route", confirmedByUser: false,
            store: f.store, broker: f.broker, timeout: .seconds(2), authenticationTimeout: .seconds(2),
            networkActivity: activity)
        XCTAssertNotNil(unconfirmed.failure); XCTAssertNil(unconfirmed.peer)
        XCTAssertEqual(f.vault.counts.reads, 0)
        if mode == "host-pin-jump-revoked" {
            try await f.store.revokeLocally(fingerprint: identities[hops.count - 1].fingerprint)
        } else if mode == "host-pin-jump-revoked-host" {
            let pin = try WorkspaceDocument.HostKey(algorithm: pins[0].algorithm, fingerprint: pins[0].fingerprint)
            try await f.store.revokeHostLocally(workspaceID: f.installed.id, trustID: "hop-trust-0", key: pin)
        }
        func probe(using authority: SSHAuthenticationBroker? = nil) async -> WorkspaceRouteProbe.Result {
            await WorkspaceRouteProbe.run(workspaceID: f.installed.id, expectedRevision: f.installed.revision,
                routeID: "route", confirmedByUser: true, store: f.store, broker: authority ?? f.broker,
                passwordPrompter: passwordHop ? prompt : nil, keyboardInteractivePrompter: interactiveHop ? prompt : nil,
                timeout: .seconds(5), authenticationTimeout: .seconds(5), networkActivity: activity)
        }
        let result: WorkspaceRouteProbe.Result
        if ["host-pin-jump-cancel-signature", "host-pin-jump-revoke-during-signature"].contains(mode) {
            let signer = SSHJumpPausedSigner(f.vault, pauseRouteID: "hop-\(hops.count - 1)")
            let broker = SSHAuthenticationBroker(store: f.store, signer: signer, support: support)
            await broker.resume()
            let task = Task { await probe(using: broker) }
            let deadline = ContinuousClock.now + .seconds(5)
            while !(await signer.isPaused), ContinuousClock.now < deadline { try await Task.sleep(for: .milliseconds(1)) }
            let paused = await signer.isPaused
            XCTAssertTrue(paused)
            XCTAssertGreaterThan(activity.accounting().connections, 0)
            XCTAssertThrowsError(try activity.beginOfflineRestore()) {
                XCTAssertEqual($0 as? WorkspaceNetworkError, .connectionsActive)
            }
            if mode == "host-pin-jump-cancel-signature" || !paused { task.cancel() }
            else {
                // An alternative key keeps this hop usable in principle, but
                // cannot replace the exact authorization already being signed.
                try await f.store.revokeLocally(fingerprint: identities[hops.count - 1].fingerprint)
                await signer.release()
            }
            result = await task.value
            XCTAssertNotNil(result.failure); XCTAssertNil(result.peer); XCTAssertNil(result.observedIdentity)
            XCTAssertEqual(f.vault.counts.reads, hops.count)
            XCTAssertEqual(f.vault.counts.signatures,
                hops.count - (mode == "host-pin-jump-cancel-signature" ? 1 : 0))
        } else {
            result = await probe()
        }
        XCTAssertEqual(activity.accounting().connections, 0)
        if ["host-pin-jump-wrong-hop", "host-pin-jump-revoked", "host-pin-jump-revoked-host"].contains(mode) {
            XCTAssertNotNil(result.failure); XCTAssertNil(result.peer); XCTAssertNil(result.observedIdentity)
            let signatures = mode == "host-pin-jump-wrong-hop" ? hops.count - 1 : 0
            XCTAssertEqual(f.vault.counts.reads, signatures); XCTAssertEqual(f.vault.counts.signatures, signatures)
            return
        }
        if mode == "host-pin-jump-cancel-signature" || mode == "host-pin-jump-revoke-during-signature" { return }

        XCTAssertTrue(["host-pin-jump-observe", "host-pin-jump-connect", "host-pin-jump-password", "host-pin-jump-interactive"].contains(mode))
        XCTAssertNil(result.failure); XCTAssertEqual(result.hostKey, .pinMismatch)
        let observed = try XCTUnwrap(result.observedIdentity)
        XCTAssertEqual(observed.blob, destinationHost)
        XCTAssertEqual(observed.fingerprint, f.host.fingerprint)
        XCTAssertEqual(f.vault.counts.reads, promptedHop ? 0 : hops.count)
        XCTAssertEqual(f.vault.counts.signatures, promptedHop ? 0 : hops.count)
        let passwordCalls = await prompt.passwordCalls, interactiveCalls = await prompt.interactiveCalls
        XCTAssertEqual(passwordCalls, passwordHop ? 1 : 0)
        XCTAssertEqual(interactiveCalls, interactiveHop ? 1 : 0)
        let review = try await f.store.reviewHostKeyPin(workspaceID: f.installed.id,
            expectedRevision: f.installed.revision, routeID: "route", key: f.host, support: support)
        let pinned = try await f.store.acceptHostKeyPin(review, confirmedByUser: true, support: support)
        XCTAssertTrue(pinned.connectLater); XCTAssertNotEqual(pinned.revision, f.installed.revision)
        XCTAssertEqual(pinned.manifest, f.installed.manifest)
        XCTAssertEqual(pinned.envelopeDigest, f.installed.envelopeDigest)
        XCTAssertTrue(try XCTUnwrap(pinned.importedDocument().hostTrust.first).pins.isEmpty)
        XCTAssertEqual(try XCTUnwrap(pinned.document().hostTrust.first).pins, [f.host])
        XCTAssertEqual(f.vault.counts.signatures, promptedHop ? 0 : hops.count)
        if mode == "host-pin-jump-connect" {
            let approved = try await f.store.approveConnections(workspaceID: pinned.id,
                expectedRevision: pinned.revision, confirmedByUser: true)
            let connection = try await WorkspaceNativeSSHConnection.connect(workspaceID: pinned.id,
                expectedRevision: approved.revision, machineID: "machine", routeID: "route", credentialID: "key",
                confirmedByUser: true, store: f.store, broker: f.broker, networkActivity: activity,
                connectionTimeout: .seconds(5), authenticationTimeout: .seconds(5))
            await connection.close()
            XCTAssertEqual(f.vault.counts.reads, 2 * hops.count + 1)
            XCTAssertEqual(f.vault.counts.signatures, 2 * hops.count + 1)
            XCTAssertEqual(activity.accounting().connections, 0)
        }
    }

    private func exerciseLiveJump(mode: String, destinationPort: UInt16, destinationHost: Data,
                                  environment: [String: String]) async throws {
        let hopPort = try XCTUnwrap(environment["FT_WORKSPACE_SSH_JUMP_PORT"].flatMap(UInt16.init))
        let hopHost = try XCTUnwrap(environment["FT_WORKSPACE_SSH_JUMP_HOSTKEY"].flatMap { Data(base64Encoded: $0) })
        let independent = try await SSHWorkspaceTestFixture.make(seed: Data(32..<64))
        let record = try XCTUnwrap(independent.archive.keys.first)
        let hopKey = PrivateKeyRecord(credentialID: "hop-key", container: record.container, publicBlob: record.publicBlob)
        let hopIdentity = try SSHPublicIdentity(blob: hopKey.publicBlob)
        let hopPin = try SSHPublicIdentity(blob: mode == "jump-wrong-hop" ? hopKey.publicBlob : hopHost)
        let f = try await SSHWorkspaceTestFixture.make(hostname: "target.internal.invalid", port: destinationPort,
            hostBlob: mode == "jump-wrong-destination" ? nil : destinationHost, additionalKeys: [hopKey]) { workspace in
            var routes = workspace["routes"] as! [[String: Any]]
            var hop = routes[0]
            hop["id"] = "hop"; hop["mode"] = "frankenterm_mux"
            hop["host"] = "127.0.0.1"; hop["port"] = Int(hopPort); hop["host_trust_ref"] = "hop-trust"
            hop["session_creation"] = nil
            hop["credential_refs"] = ["jump-revoke-hop-after-auth", "jump-revoke-during-signature"].contains(mode)
                ? ["hop-key", "key"] : ["hop-key"]
            if ["jump-hop-key-fallback", "jump-hop-refused"].contains(mode) { hop["credential_refs"] = ["key", "hop-key"] }
            routes[0]["jump_routes"] = ["hop"]
            routes.append(hop); workspace["routes"] = routes
            var credentials = workspace["credentials"] as! [[String: Any]]
            credentials.append(["id": "hop-key", "algorithm": hopIdentity.algorithm,
                "public_fingerprint": hopIdentity.fingerprint, "requirement": "matching_private_key", "private_material": "not_included"])
            workspace["credentials"] = credentials
            var trusts = workspace["host_trust"] as! [[String: Any]]
            trusts.append(["id": "hop-trust", "host": "127.0.0.1", "port": Int(hopPort), "revoked_keys": [],
                "pins": [["algorithm": hopPin.algorithm, "fingerprint": hopPin.fingerprint]]])
            workspace["host_trust"] = trusts
        }
        XCTAssertNotEqual(f.publicBlob, hopKey.publicBlob)
        XCTAssertNotEqual(destinationHost, hopHost)
        let activity = WorkspaceNetworkActivity()
        if mode == "jump-probe" {
            let route = try XCTUnwrap(f.archive.workspace.routes.first(where: { $0.id == "route" }))
            let result = await WorkspaceRouteProbe.run(route: route, document: f.archive.workspace, networkActivity: activity)
            XCTAssertEqual(result.failure as? NativeSSHError, .jumpAuthenticationRequired)
            XCTAssertNil(result.peer)
            XCTAssertEqual(activity.accounting().connections, 0)
            XCTAssertEqual(f.vault.counts.reads, 0)
            return
        }
        if ["jump-success", "jump-auth-only", "jump-hop-key-fallback"].contains(mode) {
            try await exerciseLiveOwner(f, mode: mode == "jump-success" ? "owner-success" : "owner-connect-only",
                expectedAuthentications: 2, expectedIdentityReads: mode == "jump-hop-key-fallback" ? 3 : 2,
                expectedHops: [.init(routeID: "hop", authentication: .publicKey("hop-key"))])
            return
        }
        if mode == "jump-revoked" { try await f.store.revokeLocally(fingerprint: hopIdentity.fingerprint) }
        func connect(using authority: SSHAuthenticationBroker? = nil) async throws -> WorkspaceNativeSSHConnection {
            try await WorkspaceNativeSSHConnection.connect(workspaceID: f.installed.id, expectedRevision: f.installed.revision,
                machineID: "machine", routeID: "route", credentialID: "key", confirmedByUser: true, store: f.store,
                broker: authority ?? f.broker, networkActivity: activity, connectionTimeout: .seconds(5), authenticationTimeout: .seconds(5))
        }
        if mode == "jump-cancel-signature" || mode == "jump-revoke-during-signature" {
            let signer = SSHJumpPausedSigner(f.vault)
            let broker = SSHAuthenticationBroker(store: f.store, signer: signer, support: WorkspaceNativeSSHAuthentication.routeSupport)
            await broker.resume()
            let task = Task { try await connect(using: broker) }
            let deadline = ContinuousClock.now + .seconds(5)
            while !(await signer.isPaused), ContinuousClock.now < deadline { try await Task.sleep(for: .milliseconds(1)) }
            let paused = await signer.isPaused
            XCTAssertTrue(paused)
            if mode == "jump-cancel-signature" || !paused { task.cancel() }
            else {
                try await f.store.revokeLocally(fingerprint: hopIdentity.fingerprint)
                let states = try await f.store.routeReadiness(workspaceID: f.installed.id,
                    support: WorkspaceNativeSSHAuthentication.routeSupport)
                XCTAssertTrue(try XCTUnwrap(states.first(where: { $0.routeID == "route" })).isLocallyReady)
                await signer.release()
            }
            do {
                let owner = try await task.value
                await owner.close()
                XCTFail("A retired nested signature published a connection")
            } catch {
                if mode == "jump-cancel-signature" { XCTAssertTrue(error is CancellationError) }
            }
            XCTAssertEqual(f.vault.counts.reads, 2)
            XCTAssertEqual(f.vault.counts.signatures, mode == "jump-cancel-signature" ? 1 : 2)
        } else if mode == "jump-revoke-hop-after-auth" {
            let owner = try await connect()
            do {
                try await f.store.revokeLocally(fingerprint: hopIdentity.fingerprint)
                let states = try await f.store.routeReadiness(workspaceID: f.installed.id,
                    support: WorkspaceNativeSSHAuthentication.routeSupport)
                // Another key keeps the graph ready, but must not silently
                // replace the selected live hop's revoked authorization.
                XCTAssertTrue(try XCTUnwrap(states.first(where: { $0.routeID == "route" })).isLocallyReady)
                let sink = SSHWorkspaceTerminalProbe(identity: owner.identity), coordinator = try TerminalInputCoordinator()
                await refuse {
                    _ = try await owner.openTerminal(geometry: .init(columns: 80, rows: 24), coordinator: coordinator) {
                        try await sink.prepare($0, fail: false)
                    }
                }
                let summary = await sink.summary()
                XCTAssertNil(summary.0)
                await owner.close()
            } catch { await owner.close(); throw error }
        } else {
            XCTAssertTrue(["jump-wrong-hop", "jump-wrong-destination", "jump-revoked", "jump-hop-refused"].contains(mode))
            do {
                let owner = try await connect()
                await owner.close()
                XCTFail("A rejected jump path authenticated")
            } catch {
                XCTAssertFalse((error as? NativeSSHError)?.isCredentialRefused == true)
            }
            let expected = mode == "jump-wrong-destination" ? 1 : 0
            XCTAssertEqual(f.vault.counts.reads, mode == "jump-hop-refused" ? 2 : expected)
            XCTAssertEqual(f.vault.counts.signatures, expected)
        }
        XCTAssertEqual(activity.accounting().connections, 0)
    }

    private func exerciseLiveJumpChain(mode: String, destinationPort: UInt16, destinationHost: Data,
                                       environment: [String: String]) async throws {
        struct Hop: Decodable { let port: UInt16; let hostKey: String }
        let encoded = try XCTUnwrap(environment["FT_WORKSPACE_SSH_JUMP_CHAIN"]?.data(using: .utf8))
        let hops = try JSONDecoder().decode([Hop].self, from: encoded)
        XCTAssertTrue((2...3).contains(hops.count))
        let hostKeys = try hops.map { try XCTUnwrap(Data(base64Encoded: $0.hostKey)) }
        var keys: [PrivateKeyRecord] = []
        for index in hops.indices {
            let seed = Data((0..<32).map { UInt8((index + 1) * 32 + $0) })
            let independent = try await SSHWorkspaceTestFixture.make(seed: seed)
            let record = try XCTUnwrap(independent.archive.keys.first)
            keys.append(.init(credentialID: "hop-key-\(index)", container: record.container, publicBlob: record.publicBlob))
        }
        let identities = try keys.map { try SSHPublicIdentity(blob: $0.publicBlob) }
        let revokedIndex = mode == "jump-chain-revoke-last-hop" ? hops.count - 1 :
            (mode == "jump-chain-revoke-middle-hop" ? 1 : 0)
        let keepsReady = ["jump-chain-revoke-first-hop", "jump-chain-revoke-middle-hop",
                          "jump-chain-revoke-last-hop", "jump-chain-revoke-during-signature"].contains(mode)
        let repeats = ["jump-chain-hop-key-fallback", "jump-chain-hop-refused"].contains(mode)
        let pins = try hostKeys.enumerated().map { index, host in
            try SSHPublicIdentity(blob: mode == "jump-chain-wrong-hop" && index == hops.count - 1 ? keys[index].publicBlob : host)
        }
        let f = try await SSHWorkspaceTestFixture.make(hostname: "target.internal.invalid", port: destinationPort,
            hostBlob: mode == "jump-chain-wrong-destination" ? nil : destinationHost, additionalKeys: keys) { workspace in
            var routes = workspace["routes"] as! [[String: Any]]
            let template = routes[0]
            routes[0]["jump_routes"] = hops.indices.map { "hop-\($0)" }
            var credentials = workspace["credentials"] as! [[String: Any]]
            var trusts = workspace["host_trust"] as! [[String: Any]]
            for index in hops.indices {
                let host = index == 0 ? "127.0.0.1" : "target.internal.invalid"
                var hop = template
                hop["id"] = "hop-\(index)"; hop["mode"] = "frankenterm_mux"
                hop["host"] = host; hop["port"] = Int(hops[index].port)
                hop["host_trust_ref"] = "hop-trust-\(index)"; hop["jump_routes"] = [String]()
                hop["session_creation"] = nil; hop["attach_policy"] = "existing_only"
                hop["credential_refs"] = keepsReady && index == revokedIndex ? ["hop-key-\(index)", "key"] : ["hop-key-\(index)"]
                if repeats && index == hops.count - 1 { hop["credential_refs"] = ["key", "hop-key-\(index)"] }
                routes.append(hop)
                credentials.append(["id": "hop-key-\(index)", "algorithm": identities[index].algorithm,
                    "public_fingerprint": identities[index].fingerprint, "requirement": "matching_private_key", "private_material": "not_included"])
                trusts.append(["id": "hop-trust-\(index)", "host": host, "port": Int(hops[index].port), "revoked_keys": [],
                    "pins": [["algorithm": pins[index].algorithm, "fingerprint": pins[index].fingerprint]]])
            }
            workspace["routes"] = routes; workspace["credentials"] = credentials; workspace["host_trust"] = trusts
        }
        XCTAssertEqual(Set(hostKeys + [destinationHost]).count, hops.count + 1)
        XCTAssertEqual(Set(keys.map(\.publicBlob) + [f.publicBlob]).count, hops.count + 1)
        if ["jump-chain-success", "jump-chain-auth-only", "jump-chain-hop-key-fallback"].contains(mode) {
            let authentications = repeats ? 2 * hops.count : hops.count + 1
            try await exerciseLiveOwner(f, mode: mode == "jump-chain-success" ? "owner-success" : "owner-connect-only",
                expectedAuthentications: authentications, expectedIdentityReads: authentications + (repeats ? 1 : 0),
                expectedHops: hops.indices.map { .init(routeID: "hop-\($0)", authentication: .publicKey("hop-key-\($0)")) })
            return
        }
        let activity = WorkspaceNetworkActivity()
        func connect(using authority: SSHAuthenticationBroker? = nil) async throws -> WorkspaceNativeSSHConnection {
            try await WorkspaceNativeSSHConnection.connect(workspaceID: f.installed.id, expectedRevision: f.installed.revision,
                machineID: "machine", routeID: "route", credentialID: "key", confirmedByUser: true, store: f.store,
                broker: authority ?? f.broker, networkActivity: activity, connectionTimeout: .seconds(5), authenticationTimeout: .seconds(5))
        }
        if mode == "jump-chain-cancel-signature" || mode == "jump-chain-revoke-during-signature" {
            let signer = SSHJumpPausedSigner(f.vault)
            let broker = SSHAuthenticationBroker(store: f.store, signer: signer, support: WorkspaceNativeSSHAuthentication.routeSupport)
            await broker.resume()
            let task = Task { try await connect(using: broker) }
            let deadline = ContinuousClock.now + .seconds(5)
            while !(await signer.isPaused), ContinuousClock.now < deadline { try await Task.sleep(for: .milliseconds(1)) }
            let paused = await signer.isPaused
            XCTAssertTrue(paused)
            if mode == "jump-chain-cancel-signature" || !paused { task.cancel() }
            else {
                try await f.store.revokeLocally(fingerprint: identities[revokedIndex].fingerprint)
                let states = try await f.store.routeReadiness(workspaceID: f.installed.id, support: WorkspaceNativeSSHAuthentication.routeSupport)
                XCTAssertTrue(try XCTUnwrap(states.first(where: { $0.routeID == "route" })).isLocallyReady)
                await signer.release()
            }
            do {
                let owner = try await task.value
                await owner.close()
                XCTFail("A cancelled or ancestor-revoked chain published a destination connection")
            } catch {
                if mode == "jump-chain-cancel-signature" { XCTAssertTrue(error is CancellationError) }
            }
            XCTAssertEqual(f.vault.counts.reads, hops.count + 1)
            XCTAssertEqual(f.vault.counts.signatures, hops.count + (mode == "jump-chain-cancel-signature" ? 0 : 1))
        } else if keepsReady {
            let owner = try await connect()
            do {
                try await f.store.revokeLocally(fingerprint: identities[revokedIndex].fingerprint)
                let states = try await f.store.routeReadiness(workspaceID: f.installed.id, support: WorkspaceNativeSSHAuthentication.routeSupport)
                XCTAssertTrue(try XCTUnwrap(states.first(where: { $0.routeID == "route" })).isLocallyReady)
                let sink = SSHWorkspaceTerminalProbe(identity: owner.identity), coordinator = try TerminalInputCoordinator()
                await refuse {
                    _ = try await owner.openTerminal(geometry: .init(columns: 80, rows: 24), coordinator: coordinator) {
                        try await sink.prepare($0, fail: false)
                    }
                }
                let summary = await sink.summary()
                XCTAssertNil(summary.0)
                await owner.close()
            } catch { await owner.close(); throw error }
        } else {
            XCTAssertTrue(["jump-chain-wrong-hop", "jump-chain-wrong-destination", "jump-chain-revoked", "jump-chain-hop-refused"].contains(mode))
            if mode == "jump-chain-revoked" { try await f.store.revokeLocally(fingerprint: identities[1].fingerprint) }
            do {
                let owner = try await connect()
                await owner.close()
                XCTFail("A rejected chain authenticated its destination")
            } catch {
                XCTAssertFalse((error as? NativeSSHError)?.isCredentialRefused == true)
            }
            let signatures = mode == "jump-chain-wrong-destination" ? hops.count :
                (mode == "jump-chain-wrong-hop" ? hops.count - 1 : (mode == "jump-chain-hop-refused" ? 2 * (hops.count - 1) : 0))
            XCTAssertEqual(f.vault.counts.reads, signatures + (mode == "jump-chain-hop-refused" ? 2 : 0))
            XCTAssertEqual(f.vault.counts.signatures, signatures)
        }
        XCTAssertEqual(activity.accounting().connections, 0)
    }

    private func exerciseLiveMuxAuthentication(_ f: SSHWorkspaceTestFixture, revoked: Bool) async throws {
        let activity = WorkspaceNetworkActivity()
        func connect() async throws -> WorkspaceNativeSSHConnection {
            try await WorkspaceNativeSSHConnection.connect(workspaceID: f.installed.id,
                expectedRevision: f.installed.revision, machineID: "machine", routeID: "route", credentialID: "key",
                confirmedByUser: true, store: f.store, broker: f.broker, networkActivity: activity,
                connectionTimeout: .seconds(5), authenticationTimeout: .seconds(5),
                // This test qualifies the real authentication path for a mux
                // route. It never opens a channel or invokes a mux codec.
                muxClientFactory: { throw TerminalMuxError.unavailable })
        }
        if revoked {
            try await f.store.revokeHostLocally(workspaceID: f.installed.id, trustID: "trust", key: f.host)
            await refuse { _ = try await connect() }
            XCTAssertEqual(f.vault.counts.reads, 0); XCTAssertEqual(f.vault.counts.signatures, 0)
            XCTAssertEqual(activity.accounting().connections, 0)
            return
        }
        let owner = try await connect()
        do {
            XCTAssertNotNil(owner.muxControl)
            XCTAssertEqual(owner.peer.hostKey, f.hostBlob)
            XCTAssertEqual(owner.scope.workspaceID, f.installed.id)
            XCTAssertEqual(owner.scope.workspaceRevision, f.installed.revision)
            XCTAssertEqual(owner.scope.routeID, "route")
            XCTAssertEqual(f.vault.counts.reads, 1); XCTAssertEqual(f.vault.counts.signatures, 1)
            let authorization = try await f.broker.authorization(workspaceID: f.installed.id,
                expectedRevision: f.installed.revision, routeID: "route", credentialID: "key", presentedHostKey: f.host)
            XCTAssertEqual(authorization.routeMode, "frankenterm_mux")
            let route = try XCTUnwrap(f.archive.workspace.routes.first)
            XCTAssertEqual(route.mode, "frankenterm_mux")
            XCTAssertEqual(route.attachPolicy, "existing_only")
            XCTAssertNil(route.sessionCreation)
            await owner.close()
            XCTAssertEqual(activity.accounting().connections, 0)
        } catch { await owner.close(); throw error }
    }

    private func exerciseLiveOwner(_ f: SSHWorkspaceTestFixture, mode: String, expectedAuthentications: Int = 1,
                                   expectedIdentityReads: Int? = nil,
                                   expectedHops: [WorkspaceSSHConnectionSelection.Hop]? = nil) async throws {
        let activity = WorkspaceNetworkActivity()
        let owner = try await WorkspaceNativeSSHConnection.connect(workspaceID: f.installed.id,
            expectedRevision: f.installed.revision, machineID: "machine", routeID: "route", credentialID: "key",
            confirmedByUser: true, store: f.store, broker: f.broker, networkActivity: activity,
            connectionTimeout: .seconds(5), authenticationTimeout: .seconds(5))
        do {
            XCTAssertEqual(activity.accounting().connections, 1)
            XCTAssertThrowsError(try activity.beginOfflineRestore()) {
                XCTAssertEqual($0 as? WorkspaceNetworkError, .connectionsActive)
            }
            XCTAssertEqual(owner.workspaceRevision, f.installed.revision)
            if let expectedHops {
                XCTAssertEqual(owner.successfulConnectionSelection,
                    .init(workspaceID: f.installed.id, expectedRevision: f.installed.revision,
                        machineID: "machine", routeID: "route", authentication: .publicKey("key"), hops: expectedHops),
                    "Retain only the keys that succeeded on the final chain, without failed candidates or duplicate prefixes")
            }
            XCTAssertEqual(f.vault.counts.reads, expectedIdentityReads ?? expectedAuthentications)
            XCTAssertEqual(f.vault.counts.signatures, expectedAuthentications)
            if mode == "owner-connect-only" {
                await owner.close()
                XCTAssertEqual(activity.accounting().connections, 0)
                return
            }
            let coordinator = try TerminalInputCoordinator(), sink = SSHWorkspaceTerminalProbe(identity: owner.identity)
            if mode == "owner-marker-failure" {
                await refuse {
                    _ = try await owner.openTerminal(geometry: .init(columns: 80, rows: 24), coordinator: coordinator) {
                        try await sink.prepare($0, fail: true)
                    }
                }
            } else {
                let pump = try await owner.openTerminal(geometry: .init(columns: 80, rows: 24), coordinator: coordinator) {
                    try await sink.prepare($0, fail: false)
                }
                XCTAssertEqual(pump.source.identity, owner.identity)
                let stream = try await coordinator.makeStream(sceneID: UUID())
                let focus = try await coordinator.changeFocus(stream, to: pump.source)
                if mode == "owner-revoked" {
                    _ = try await coordinator.submit(focus, encodedBytes: Data("must-not-leave\r".utf8))
                    try await f.store.revokeLocally(fingerprint: f.archive.workspace.credentials[0].fingerprint)
                    let result = try await coordinator.drainOne(pump.source)
                    XCTAssertEqual(result, .connectionClosed)
                    try await pump.disconnect()
                } else if mode == "owner-close-before-run" {
                    await owner.close()
                    await refuse { _ = try await coordinator.submit(focus, encodedBytes: Data("must-not-queue\r".utf8)) }
                } else {
                    XCTAssertEqual(mode, "owner-success")
                    let bytes = Data("Imported key → owned terminal.\rEND-SESSION\r".utf8)
                    _ = try await coordinator.submit(focus, encodedBytes: bytes)
                    try await owner.requestResize(.init(columns: 132, rows: 42))
                    let run = Task { try await pump.run(consumer: sink) }
                    let watchdog = Task { try await Task.sleep(for: .seconds(10)); pump.requestStop() }
                    defer { watchdog.cancel() }
                    let result = try await run.value, summary = await sink.summary()
                    XCTAssertEqual(result, .completed(.init(remoteExit: nil, channelClosed: true)))
                    XCTAssertEqual(summary.0, owner.identity)
                    XCTAssertEqual(summary.1, Data("ready\r\nstderr\r\n".utf8) + bytes)
                    XCTAssertTrue(summary.2)
                    XCTAssertEqual(summary.3?.columns, 132); XCTAssertEqual(summary.3?.rows, 42)
                }
                _ = try await coordinator.suspend(focus)
                let remaining = try await coordinator.pendingOutcomes(pump.source)
                if !remaining.outcomes.isEmpty { try await coordinator.acknowledgeOutcomes(remaining) }
                try await coordinator.retire(pump.source)
            }
            await owner.close()
            XCTAssertEqual(activity.accounting().connections, 0)
            let offline = try activity.beginOfflineRestore()
            XCTAssertEqual(activity.accounting().offlineRestores, 1)
            withExtendedLifetime(offline) {}
        } catch { await owner.close(); throw error }
    }
}
