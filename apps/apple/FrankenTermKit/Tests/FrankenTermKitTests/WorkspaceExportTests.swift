import Foundation
import XCTest
@testable import FrankenTermKit

final class WorkspaceExportTests: XCTestCase {
    private let crypto = TestCryptography()

    private func fixture(aliasAlgorithm: String = "ssh-ed25519", aliasFingerprint: String? = nil,
                         sourceKind: String? = nil) throws -> WorkspaceDocument {
        let (_, identity) = try sampleKey(using: crypto)
        var root = try XCTUnwrap(JSONSerialization.jsonObject(with: sampleManifest(fingerprint: identity)) as? [String: Any])
        var workspace = try XCTUnwrap(root["workspace"] as? [String: Any])
        var source = try XCTUnwrap(root["source"] as? [String: Any])
        if let sourceKind { source["kind"] = sourceKind }
        source["export_sequence"] = NSNumber(value: UInt64.max)
        root["source"] = source
        workspace["groups"] = [
            ["id": "all", "name": "All machines", "machine_order": ["archive", "gpu", "build"], "auto_connect": false],
            ["id": "selected", "name": "Build fleet", "machine_order": ["build", "gpu"], "auto_connect": true],
            ["id": "other", "name": "Archive", "machine_order": ["archive"], "auto_connect": false],
            ["id": "empty", "name": "Empty", "machine_order": [], "auto_connect": false]
        ]
        workspace["machines"] = [
            ["id": "gpu", "name": "GPU", "theme_ref": "theme", "route_refs": ["gpu-route"], "preferred_route_ref": "gpu-route", "auto_connect": false],
            ["id": "archive", "name": "Archive", "theme_ref": "unused-theme", "route_refs": ["archive-route"], "preferred_route_ref": "archive-route", "auto_connect": true],
            ["id": "build", "name": "Build", "theme_ref": "theme", "route_refs": ["build-route", "fallback-route"], "preferred_route_ref": "build-route", "auto_connect": true]
        ]
        func route(_ id: String, credentials: [String], hops: [String] = [], methods: [String] = ["publickey"], required: [String] = []) -> [String: Any] {
            ["id": id, "mode": "direct_ssh", "host": id + ".example.invalid", "port": 22, "user": "operator",
             "credential_refs": credentials, "authentication_methods": methods, "host_trust_ref": id + "-trust",
             "jump_routes": hops, "session_creation": "on_select", "required_capabilities": required]
        }
        let routes = [
            route("second-hop", credentials: ["jump-key"]),
            route("archive-route", credentials: ["key", "unselected-only"]),
            route("build-route", credentials: ["key-alias", "alternative-key"], hops: ["first-hop"], methods: ["publickey", "keyboard-interactive"]),
            route("fallback-route", credentials: [], methods: ["password"], required: ["reviewed-password-policy"]),
            route("gpu-route", credentials: ["key-alias"]),
            route("first-hop", credentials: ["jump-key"], hops: ["second-hop"])
        ]
        workspace["routes"] = routes
        func fingerprint(_ byte: UInt8) -> String {
            "SHA256:" + Data(repeating: byte, count: 32).base64EncodedString().replacingOccurrences(of: "=", with: "")
        }
        func credential(_ id: String, fingerprint: String, algorithm: String = "ssh-ed25519") -> [String: Any] {
            ["id": id, "algorithm": algorithm, "public_fingerprint": fingerprint,
             "requirement": "matching_private_key", "private_material": "not_included"]
        }
        workspace["credentials"] = [
            credential("key", fingerprint: identity),
            credential("alternative-key", fingerprint: fingerprint(1)),
            credential("unselected-only", fingerprint: fingerprint(2)),
            credential("key-alias", fingerprint: aliasFingerprint ?? identity, algorithm: aliasAlgorithm),
            credential("jump-key", fingerprint: fingerprint(3))
        ]
        workspace["host_trust"] = routes.map { route -> [String: Any] in
            ["id": route["host_trust_ref"]!, "host": route["host"]!, "port": route["port"]!,
             "claimed_source": "mac_known_hosts", "pins": [["algorithm": "ssh-ed25519", "fingerprint": fingerprint(4)]],
             "revoked_keys": [["algorithm": "ssh-ed25519", "fingerprint": fingerprint(5)]]]
        }
        let themes = try XCTUnwrap(workspace["themes"] as? [[String: Any]])
        var unused = try XCTUnwrap(themes.first)
        unused["id"] = "unused-theme"; unused["name"] = "Not selected"
        workspace["themes"] = [unused] + themes
        workspace["preferences"] = ["initial_machine_ref": "archive", "initial_group_ref": "all", "connect_on_open": true]
        root["workspace"] = workspace
        return try WorkspaceDocument(data: JSONSerialization.data(withJSONObject: root, options: [.sortedKeys]))
    }

    func testSelectionIncludesTheCompleteRouteClosureAndPreservesOrderAndPolicy() throws {
        let original = try fixture(), raw = original.raw
        let selection = try WorkspaceExportSelection(workspace: original, groupID: "selected")
        let selected = selection.document
        XCTAssertEqual(selected.groups.map(\.id), ["selected"])
        XCTAssertEqual(selected.groups[0].machineOrder, ["build", "gpu"])
        XCTAssertTrue(selected.groups[0].autoConnect)
        XCTAssertEqual(selection.orderedMachines.map(\.id), ["build", "gpu"])
        XCTAssertEqual(selected.machines.map(\.id), ["gpu", "build"], "retain record order separately from navigation order")
        XCTAssertEqual(selected.routes.map(\.id), ["second-hop", "build-route", "fallback-route", "gpu-route", "first-hop"])
        XCTAssertEqual(selected.credentials.map(\.id), ["alternative-key", "key-alias", "jump-key"])
        XCTAssertEqual(selected.themes.map(\.id), ["theme"])
        XCTAssertEqual(selected.hostTrust.map(\.id), selected.routes.map { $0.id + "-trust" })
        XCTAssertEqual(selected.routes.first(where: { $0.id == "build-route" })?.credentialIDs, ["key-alias", "alternative-key"])
        XCTAssertEqual(selected.routes.first(where: { $0.id == "build-route" })?.authenticationMethods, [.publicKey, .keyboardInteractive])
        XCTAssertEqual(selected.routes.first(where: { $0.id == "fallback-route" })?.requiredCapabilities, ["reviewed-password-policy"])
        XCTAssertEqual(selected.initialGroupID, "selected")
        XCTAssertEqual(selected.initialMachineID, "build")
        XCTAssertEqual(selected.exporterID, original.exporterID)
        XCTAssertEqual(selected.id, original.id)
        XCTAssertNotEqual(selected.bundleID, original.bundleID)
        XCTAssertEqual(original.raw, raw, "selection never mutates the source snapshot")

        let before = try StrictJSON.decode(original.raw).object()
        let after = try StrictJSON.decode(selected.raw).object()
        XCTAssertEqual(before["source"], after["source"])
        XCTAssertEqual(try after.required("source").object().required("export_sequence").uint(), UInt64.max)
        let beforeWorkspace = try before.required("workspace").object()
        let afterWorkspace = try after.required("workspace").object()
        for field in ["groups", "machines", "routes", "credentials", "host_trust", "themes"] {
            let originalRecords = try beforeWorkspace.required(field).array()
            for retained in try afterWorkspace.required(field).array() {
                XCTAssertTrue(originalRecords.contains(retained), "\(field) lost an original policy or palette value")
            }
        }
    }

    func testInitialSelectionIsKeptWhenItBelongsToTheChosenGroup() throws {
        let selection = try WorkspaceExportSelection(workspace: fixture(), groupID: "other")
        XCTAssertEqual(selection.document.initialMachineID, "archive")
        XCTAssertEqual(selection.document.initialGroupID, "other")
        XCTAssertEqual(selection.orderedMachines.map(\.id), ["archive"])
        XCTAssertThrowsError(try WorkspaceExportSelection(workspace: fixture(), groupID: "empty"))
        XCTAssertThrowsError(try WorkspaceExportSelection(workspace: fixture(), groupID: "absent"))
    }

    func testMachineSubsetKeepsCompleteDependenciesAndPrunesEveryGroupMembership() throws {
        let source = try fixture(), raw = source.raw
        let selected = try WorkspaceExportSelection(workspace: source,
            groupIDs: ["all", "selected"], machineIDs: ["build"])
        XCTAssertEqual(selected.availableMachines.map(\.id), ["archive", "gpu", "build"])
        XCTAssertEqual(selected.orderedMachines.map(\.id), ["build"])
        XCTAssertEqual(selected.workspace.groups.map(\.id), ["all", "selected"])
        XCTAssertEqual(selected.workspace.groups.map(\.machineOrder), [["build"], ["build"]])
        XCTAssertEqual(selected.workspace.groups.map(\.autoConnect), [false, true])
        XCTAssertEqual(selected.workspace.machines.map(\.id), ["build"])
        XCTAssertEqual(selected.workspace.routes.map(\.id), ["second-hop", "build-route", "fallback-route", "first-hop"])
        XCTAssertEqual(selected.workspace.credentials.map(\.id), ["alternative-key", "key-alias", "jump-key"])
        XCTAssertEqual(selected.workspace.hostTrust.map(\.id), selected.workspace.routes.map { $0.id + "-trust" })
        XCTAssertEqual(selected.workspace.themes.map(\.id), ["theme"])
        XCTAssertEqual(selected.workspace.initialGroupID, "all")
        XCTAssertEqual(selected.workspace.initialMachineID, "build")
        XCTAssertEqual(source.raw, raw)
        XCTAssertLessThan(selected.workspace.raw.count, source.raw.count)

        let route = try XCTUnwrap(selected.workspace.routes.first { $0.id == "build-route" })
        XCTAssertEqual(route.credentialIDs, ["key-alias", "alternative-key"])
        XCTAssertEqual(route.authenticationMethods, [.publicKey, .keyboardInteractive])
        XCTAssertEqual(route.jumpRoutes, ["first-hop"])
        XCTAssertEqual(selected.workspace.routes.first { $0.id == "fallback-route" }?.requiredCapabilities,
                       ["reviewed-password-policy"])
    }

    func testMachineSubsetRejectsEmptyUnknownAndOutsideGroupChoices() throws {
        let source = try fixture()
        for machines: Set<String> in [[], ["absent"], ["archive"], ["build", "archive"]] {
            XCTAssertThrowsError(try WorkspaceExportSelection(workspace: source,
                groupIDs: ["selected"], machineIDs: machines)) {
                XCTAssertEqual($0 as? FTError, .malformed("export.machine_selection"))
            }
        }
        let implicit = try WorkspaceExportSelection(workspace: source, groupIDs: ["selected"])
        let explicit = try WorkspaceExportSelection(workspace: source,
            groupIDs: ["selected"], machineIDs: ["gpu", "build"])
        XCTAssertEqual(implicit.workspace.raw, explicit.workspace.raw)
    }

    func testMachineSubsetMovesInitialFocusPastAGroupEmptiedBySelection() throws {
        let source = try fixture()
        let selected = try WorkspaceExportSelection(workspace: source,
            groupIDs: ["selected", "other", "empty"], machineIDs: ["gpu"])
        XCTAssertEqual(selected.workspace.groups.map(\.id), ["selected", "other", "empty"])
        XCTAssertEqual(selected.workspace.groups.map(\.machineOrder), [["gpu"], [], []])
        XCTAssertEqual(selected.workspace.initialGroupID, "selected")
        XCTAssertEqual(selected.workspace.initialMachineID, "gpu")
        XCTAssertEqual(selected.availableMachines.map(\.id), ["build", "gpu", "archive"])
        XCTAssertEqual(selected.workspace.routes.map(\.id), ["gpu-route"])
        XCTAssertEqual(selected.workspace.credentials.map(\.id), ["key-alias"])
    }

    func testSendOffersOnlyTheSelectedSSHKeyAndDoesNotGrantConsent() throws {
        let source = try fixture(sourceKind: "ssh_config")
        let selection = try WorkspaceExportSelection(workspace: source, groupIDs: ["selected"], machineIDs: ["gpu"])
        let paths = ["key-alias": "~/.ssh/gpu.pub", "key": "~/.ssh/other"]
        let offer = try XCTUnwrap(selection.singleSSHKeyForSend(decisions: [:], loadedFingerprints: [], fileReferences: paths))
        let fingerprint = offer.file.fingerprint
        XCTAssertEqual(offer.machineIDs, ["gpu"])
        XCTAssertEqual(offer.file.fileReference, "~/.ssh/gpu.pub")
        XCTAssertFalse(try selection.review(decisions: [:], loadedFingerprints: []).canPrepare)
        XCTAssertThrowsError(try selection.archive(decisions: [:], keys: [], bundleID: "pending", using: crypto))
        XCTAssertEqual(offer, selection.singleSSHKeyForSend(decisions: [fingerprint: .includePrivateKey],
            loadedFingerprints: [], fileReferences: paths))
        XCTAssertNil(selection.singleSSHKeyForSend(decisions: [fingerprint: .keepReferenceOnly],
            loadedFingerprints: [], fileReferences: paths))
        XCTAssertNil(selection.singleSSHKeyForSend(decisions: [:], loadedFingerprints: [fingerprint], fileReferences: paths))
        XCTAssertNil(selection.singleSSHKeyForSend(decisions: [:], loadedFingerprints: [], fileReferences: ["key": "~/.ssh/other"]))
        XCTAssertNil(selection.singleSSHKeyForSend(decisions: [:], loadedFingerprints: [], fileReferences: ["key-alias": "%d/key"]))
        XCTAssertNotEqual(offer, selection.singleSSHKeyForSend(decisions: [:], loadedFingerprints: [],
            fileReferences: ["key-alias": "~/.ssh/replaced"]))
        let multiple = try WorkspaceExportSelection(workspace: source, groupIDs: ["selected"])
        XCTAssertNil(multiple.singleSSHKeyForSend(decisions: [:], loadedFingerprints: [], fileReferences: paths))
        let other = try WorkspaceExportSelection(workspace: fixture(sourceKind: "desktop_snapshot"),
            groupIDs: ["selected"], machineIDs: ["gpu"])
        XCTAssertNil(other.singleSSHKeyForSend(decisions: [:], loadedFingerprints: [], fileReferences: paths))
    }

    func testConfiguredKeyUsesSelectedAliasThenAnIdenticalUnselectedSourceAlias() throws {
        let source = try fixture()
        let selection = try WorkspaceExportSelection(workspace: source, groupIDs: ["selected"], machineIDs: ["gpu"])
        let fingerprint = try XCTUnwrap(selection.identities.first?.fingerprint)
        let selected = try XCTUnwrap(selection.configuredIdentityFile(for: fingerprint,
            fileReferences: ["key": "/tmp/original-key", "key-alias": "~/selected-key"]))
        XCTAssertEqual(selected.credentialID, "key-alias")
        XCTAssertEqual(selected.sourceCredentialID, "key-alias")
        XCTAssertEqual(selected.fileReference, "~/selected-key")
        let aliased = try XCTUnwrap(selection.configuredIdentityFile(for: fingerprint,
            fileReferences: ["key": "/tmp/original-key"]))
        XCTAssertEqual(aliased.credentialID, "key-alias")
        XCTAssertEqual(aliased.sourceCredentialID, "key")
        XCTAssertEqual(aliased.fingerprint, fingerprint)
        XCTAssertNotEqual(aliased, selection.configuredIdentityFile(for: fingerprint,
            fileReferences: ["key": "/tmp/replaced-key"]), "An old button must not approve a changed path.")
        XCTAssertNil(selection.configuredIdentityFile(for: fingerprint,
            fileReferences: ["unselected-only": "/tmp/unrelated-key", "unknown": "/tmp/unknown-key"]))
        let excluded = try XCTUnwrap(source.credentials.first { $0.id == "unselected-only" })
        XCTAssertNil(selection.configuredIdentityFile(for: excluded.fingerprint,
            fileReferences: ["unselected-only": "/tmp/unrelated-key"]))
    }

    func testConfiguredKeyRejectsUnresolvedNonlocalAndUnboundedPathHints() throws {
        let selection = try WorkspaceExportSelection(workspace: fixture(), groupIDs: ["selected"], machineIDs: ["gpu"])
        let fingerprint = try XCTUnwrap(selection.identities.first?.fingerprint)
        for path in ["", "relative-key", "~someone/key", "$HOME/key", "/tmp/%d/key", "/tmp/$KEY",
                     "file:///tmp/key", "https://example.invalid/key", "/tmp/key\nother", "/tmp/\u{0}",
                     "/" + String(repeating: "x", count: FTLimit.text)] {
            XCTAssertNil(selection.configuredIdentityFile(for: fingerprint, fileReferences: ["key-alias": path]))
        }
        let fallback = selection.configuredIdentityFile(for: fingerprint,
            fileReferences: ["key-alias": "$HOME/key", "key": "/tmp/matching-key"])
        XCTAssertEqual(fallback?.sourceCredentialID, "key")
    }

    func testConfiguredKeyHintDoesNotConsentAndSourceBytesMustMatchTheSelectedIdentity() throws {
        let selection = try WorkspaceExportSelection(workspace: fixture(), groupIDs: ["selected"], machineIDs: ["gpu"])
        let (key, fingerprint) = try sampleKey(using: crypto)
        let configured = try XCTUnwrap(selection.configuredIdentityFile(for: fingerprint,
            fileReferences: ["key": "/tmp/known-key"]))
        XCTAssertEqual(try selection.review(decisions: [:], loadedFingerprints: []).pendingIdentityCount, 1)
        XCTAssertThrowsError(try selection.archive(decisions: [:], keys: [], bundleID: "no-consent", using: crypto))
        let pem = Data(("-----BEGIN OPENSSH PRIVATE KEY-----\n" +
            key.container.base64EncodedString(options: [.lineLength64Characters, .endLineWithLineFeed]) +
            "\n-----END OPENSSH PRIVATE KEY-----\n").utf8)
        let reference = try XCTUnwrap(selection.workspace.credentials.first { $0.id == configured.credentialID })
        var unlocker = OpenSSHSourceKeyUnlocker(using: crypto)
        guard case let .ready(loaded) = try unlocker.select(pem: pem, reference: reference) else {
            return XCTFail("The matching clear source key should be admitted.")
        }
        XCTAssertEqual(loaded.credentialID, "key-alias")
        XCTAssertThrowsError(try selection.archive(decisions: [fingerprint: .keepReferenceOnly],
            keys: [loaded], bundleID: "reference-only", using: crypto))
        let archive = try selection.archive(decisions: [fingerprint: .includePrivateKey],
            keys: [loaded], bundleID: "approved-source-key", using: crypto)
        XCTAssertEqual(archive.keys.map(\.credentialID), ["key-alias"])

        let unrelatedFingerprint = "SHA256:" + Data(repeating: 42, count: 32).base64EncodedString().replacingOccurrences(of: "=", with: "")
        let different = try WorkspaceExportSelection(workspace: fixture(aliasFingerprint: unrelatedFingerprint),
            groupIDs: ["selected"], machineIDs: ["gpu"])
        let changedReference = try XCTUnwrap(different.workspace.credentials.first)
        XCTAssertThrowsError(try unlocker.select(pem: pem, reference: changedReference)) {
            XCTAssertEqual($0 as? OpenSSHSourceKeyError, .identityMismatch)
        }
    }

    func testSelectionAndPreparationPreserveExactFontNumberTokens() throws {
        var root = try StrictJSON.decode(fixture().raw).object()
        var content = try root.required("workspace").object()
        var themes = try content.required("themes").array()
        let index = try XCTUnwrap(themes.firstIndex { try $0.object().text("id") == "theme" })
        var theme = try themes[index].object()
        let font = JSONValue.object([
            "family": .string("Monospace"), "point_size": .number("13.5000"),
            "variations": .object(["wght": .number("4.5e2"), "opsz": .number("1.234567890123456789")])
        ])
        theme["font"] = font; themes[index] = .object(theme)
        content["themes"] = .array(themes); root["workspace"] = .object(content)
        let source = try WorkspaceDocument(data: StrictJSON.encode(.object(root)))
        let selection = try WorkspaceExportSelection(workspace: source, groupID: "selected")
        let prepared = try selection.archive(including: [], using: crypto)
        for document in [selection.document, prepared.workspace] {
            let exported = try StrictJSON.decode(document.raw).object().required("workspace").object()
                .required("themes").array()
            XCTAssertEqual(try XCTUnwrap(exported.first).object().required("font"), font)
        }
    }

    func testLoadedKeyIsReboundToSelectedAliasWithoutDuplicatingPrivateMaterial() throws {
        let original = try fixture(), selection = try WorkspaceExportSelection(workspace: original, groupID: "selected")
        let (key, _) = try sampleKey(using: crypto)
        let selected = try selection.selectedKeys(from: [key], using: crypto)
        XCTAssertEqual(selected.count, 1)
        XCTAssertEqual(selected.first?.credentialID, "key-alias")
        XCTAssertEqual(selected.first?.container, key.container)
        XCTAssertEqual(selected.first?.publicBlob, key.publicBlob)
        XCTAssertFalse(selection.document.credentials.contains { $0.id == key.credentialID })
        let archive = try selection.archive(including: [key], using: crypto)
        XCTAssertEqual(archive.keys.map(\.credentialID), ["key-alias"])
        XCTAssertEqual(archive.workspace.groups.map(\.id), ["selected"])
    }

    func testUnselectedKeysAreExcludedAndContradictoryAliasesAreRejected() throws {
        XCTAssertThrowsError(try fixture(aliasAlgorithm: "ecdsa-sha2-nistp256"))
        let unrelated = "SHA256:" + Data(repeating: 42, count: 32).base64EncodedString().replacingOccurrences(of: "=", with: "")
        let source = try fixture(aliasFingerprint: unrelated)
        let selection = try WorkspaceExportSelection(workspace: source, groupID: "selected")
        let (key, _) = try sampleKey(using: crypto)
        XCTAssertTrue(try selection.selectedKeys(from: [key], using: crypto).isEmpty)
        let archive = try selection.archive(including: [key], using: crypto)
        XCTAssertTrue(archive.keys.isEmpty)
        XCTAssertFalse(archive.workspace.credentials.contains { $0.id == "key" })
        XCTAssertNil(try archive.encoded().range(of: key.container), "unselected private material cannot reach the archive")
    }

    func testForgedAndDuplicateLoadedKeysAreRejectedBeforeSelection() throws {
        let selection = try WorkspaceExportSelection(workspace: fixture(), groupID: "selected")
        let (key, _) = try sampleKey(using: crypto)
        let forged = PrivateKeyRecord(credentialID: key.credentialID, container: key.container, publicBlob: Data(repeating: 0, count: key.publicBlob.count))
        XCTAssertThrowsError(try selection.selectedKeys(from: [forged], using: crypto))
        XCTAssertThrowsError(try selection.selectedKeys(from: [key, key], using: crypto))
        let stale = PrivateKeyRecord(credentialID: "removed-credential", container: key.container, publicBlob: key.publicBlob)
        XCTAssertThrowsError(try selection.selectedKeys(from: [stale], using: crypto))
    }

    func testEveryPreparationGetsANewBundleIDAndDecryptsToTheSelectedGroup() throws {
        let selection = try WorkspaceExportSelection(workspace: fixture(), groupID: "selected")
        let (key, _) = try sampleKey(using: crypto)
        let first = try selection.archive(including: [key], using: crypto)
        let second = try selection.archive(including: [key], using: crypto)
        XCTAssertNotEqual(first.workspace.bundleID, second.workspace.bundleID)
        XCTAssertNotEqual(first.workspace.bundleID, selection.document.bundleID)
        let exported = try FTAG.seal(first, using: crypto)
        let restored = try FTAG.open(exported.envelope, code: exported.code, using: crypto)
        XCTAssertEqual(restored.workspace.bundleID, first.workspace.bundleID)
        XCTAssertEqual(restored.workspace.groups.map(\.id), ["selected"])
        XCTAssertEqual(restored.workspace.groups[0].machineOrder, ["build", "gpu"])
        XCTAssertEqual(restored.keys.map(\.credentialID), ["key-alias"])
    }

    func testSelectionPrunesOnlyUnreferencedRevocationResourcesIncludingDetachedSameScopePolicy() throws {
        let resources = try ["archive", "detached", "hop", "destination"].map {
            try SSHRevokedHostKeys.parse(data: Data("# \($0) captured source\n".utf8))
        }
        var root = try StrictJSON.decode(fixture().raw).object()
        var workspace = try root.required("workspace").object()
        var trusts = try workspace.required("host_trust").array().map { try $0.object() }
        for (trustID, resource) in [("archive-route-trust", resources[0]), ("first-hop-trust", resources[2]), ("build-route-trust", resources[3])] {
            let index = try XCTUnwrap(trusts.firstIndex { $0["id"] == .string(trustID) })
            trusts[index]["revocation_source_refs"] = .array([.string(resource.id)])
        }
        var detached = try XCTUnwrap(trusts.first { $0["id"] == .string("build-route-trust") })
        detached["id"] = .string("detached-denial-policy")
        detached["revocation_source_refs"] = .array([.string(resources[1].id)])
        trusts.append(detached)
        workspace["host_trust"] = .array(trusts.map(JSONValue.object))
        workspace["host_revocation_sources"] = .array(resources.map(\.json))
        root["workspace"] = .object(workspace)
        let source = try WorkspaceDocument(data: StrictJSON.encode(.object(root)))
        let findings = resources.map { AirGapArchive.Portability(entityID: $0.id, setting: "revocation.snapshot", disposition: 0, reason: "Captured revocation policy.") }
        let selection = try WorkspaceExportSelection(workspace: source, groupIDs: ["selected"], machineIDs: ["build"], findings: findings)
        XCTAssertEqual(selection.workspace.hostRevocationSources.map(\.id), resources.dropFirst().map(\.id))
        let review = try selection.review(decisions: [:], loadedFingerprints: [])
        XCTAssertEqual(review.findings.filter { $0.setting == "revocation.snapshot" }.map(\.entityID), resources.dropFirst().map(\.id))
        XCTAssertTrue(selection.workspace.hostTrust.contains { $0.id == "detached-denial-policy" })
        XCTAssertFalse(selection.workspace.hostTrust.contains { $0.id == "archive-route-trust" })
        let archive = try selection.archive(including: [], using: crypto)
        let sealed = try FTAG.seal(archive, using: crypto), restored = try FTAG.open(sealed.envelope, code: sealed.code, using: crypto)
        XCTAssertEqual(restored.workspace.hostRevocationSources, selection.workspace.hostRevocationSources)
        for trust in restored.workspace.hostTrust {
            XCTAssertTrue(Set(trust.revocationSourceIDs).isSubset(of: Set(restored.workspace.hostRevocationSources.map(\.id))))
        }
    }

    func testOfflineReviewPreservesSupportedHostPoliciesWithoutPermanentUnavailableFinding() throws {
        let empty = try SSHRevokedHostKeys.parse(data: Data())
        for unknown in [false, true] {
            var root = try StrictJSON.decode(fixture().raw).object()
            var workspace = try root.required("workspace").object()
            var trusts = try workspace.required("host_trust").array().map { try $0.object() }
            let index = try XCTUnwrap(trusts.firstIndex { $0["id"] == .string("gpu-route-trust") })
            trusts[index]["host_key_algorithms"] = .array([.string("ssh-ed25519")])
            trusts[index]["ca_signature_algorithms"] = .array([.string("rsa-sha2-512")])
            trusts[index]["revocation_source_refs"] = .array([.string(empty.id)])
            var capabilities = [WorkspaceDocument.hostAlgorithmPolicyCapability, WorkspaceDocument.hostRevocationCapability]
            if unknown { capabilities.append("future.required_trust_check") }
            trusts[index]["required_capabilities"] = .array(capabilities.map(JSONValue.string))
            workspace["host_trust"] = .array(trusts.map(JSONValue.object))
            workspace["host_revocation_sources"] = .array([empty.json])
            root["workspace"] = .object(workspace)
            let source = try WorkspaceDocument(data: StrictJSON.encode(.object(root)))
            let selection = try WorkspaceExportSelection(workspace: source, groupIDs: ["selected"], machineIDs: ["gpu"])
            let review = try selection.review(decisions: [:], loadedFingerprints: [])
            XCTAssertEqual(review.blockedRouteIDs, unknown ? ["gpu-route"] : [])
            let archive = try selection.archive(including: [], using: crypto)
            let restored = try AirGapArchive(data: archive.encoded(), using: crypto)
            XCTAssertEqual(restored.workspace.hostTrust[0].requiredCapabilities, capabilities)
            XCTAssertEqual(restored.workspace.hostRevocationSources, [empty])
            XCTAssertEqual(restored.portability.contains { $0.setting == "route_readiness" && $0.disposition == 1 }, unknown)
        }
    }
}

@MainActor
final class WorkspaceMultiGroupExportTests: XCTestCase {
    private let crypto = TestCryptography()
    private var support: WorkspaceDocument.RouteSupport {
        .init(routeModes: ["direct_ssh", "frankenterm_mux"], authenticationMethods: [.publicKey, .password, .keyboardInteractive],
              credentialAlgorithms: ["ssh-ed25519"], hostKeyAlgorithms: ["ssh-ed25519"], maximumJumpHops: 2)
    }

    private func fixture(fingerprint: String = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                         sourceKind: String = "mac_snapshot",
                         change: ((inout [String: Any]) -> Void)? = nil) throws -> WorkspaceDocument {
        var root = try JSONSerialization.jsonObject(with: sampleManifest(fingerprint: fingerprint)) as! [String: Any]
        root["source"] = ["exporter_id": "mac", "kind": sourceKind, "configuration_revision": "frozen-7", "export_sequence": 7]
        var workspace = root["workspace"] as! [String: Any]
        workspace["groups"] = [
            ["id": "gpu-group", "name": "GPU", "machine_order": ["gpu"], "auto_connect": false],
            ["id": "build-group", "name": "Build", "machine_order": ["build"], "auto_connect": true],
            ["id": "both-group", "name": "Both", "machine_order": ["gpu", "build"], "auto_connect": true],
            ["id": "empty-group", "name": "Empty", "machine_order": [], "auto_connect": false]
        ]
        var machines = workspace["machines"] as! [[String: Any]]
        machines[0]["route_refs"] = ["route", "alternate"]
        machines[1]["route_refs"] = ["unused-route"]; machines[1]["preferred_route_ref"] = "unused-route"
        machines[1]["theme_ref"] = "unused-theme"
        workspace["machines"] = machines
        var route = (workspace["routes"] as! [[String: Any]])[0]
        route["credential_refs"] = ["hop-key", "selected-key"]; route["jump_routes"] = ["hop-one"]
        var alternate = route; alternate["id"] = "alternate"; alternate["jump_routes"] = []
        alternate["credential_refs"] = ["selected-key"]
        var first = route; first["id"] = "hop-one"; first["host"] = "bastion-one.invalid"
        first["host_trust_ref"] = "trust-one"; first["jump_routes"] = ["hop-two"]; first["credential_refs"] = ["hop-key"]
        var second = first; second["id"] = "hop-two"; second["host"] = "bastion-two.invalid"
        second["host_trust_ref"] = "trust-two"; second["jump_routes"] = []; second["credential_refs"] = ["selected-key"]
        var unused = alternate; unused["id"] = "unused-route"; unused["host"] = "unused.invalid"
        unused["host_trust_ref"] = "unused-trust"; unused["credential_refs"] = ["unused-key"]
        workspace["routes"] = [unused, second, route, first, alternate]
        let key = (workspace["credentials"] as! [[String: Any]])[0]
        var selected = key; selected["id"] = "selected-key"
        var hop = key; hop["id"] = "hop-key"
        var unusedKey = key; unusedKey["id"] = "unused-key"
        unusedKey["public_fingerprint"] = "SHA256:ERERERERERERERERERERERERERERERERERERERERERE"
        workspace["credentials"] = [unusedKey, selected, key, hop]
        let trust = (workspace["host_trust"] as! [[String: Any]])[0]
        var firstTrust = trust; firstTrust["id"] = "trust-one"; firstTrust["host"] = "bastion-one.invalid"
        var secondTrust = trust; secondTrust["id"] = "trust-two"; secondTrust["host"] = "bastion-two.invalid"
        var unusedTrust = trust; unusedTrust["id"] = "unused-trust"; unusedTrust["host"] = "unused.invalid"
        workspace["host_trust"] = [unusedTrust, secondTrust, trust, firstTrust]
        let theme = (workspace["themes"] as! [[String: Any]])[0]
        var unusedTheme = theme; unusedTheme["id"] = "unused-theme"; unusedTheme["name"] = "Unused"
        workspace["themes"] = [unusedTheme, theme]
        workspace["preferences"] = ["initial_machine_ref": "gpu", "initial_group_ref": "gpu-group", "connect_on_open": true]
        change?(&workspace); root["workspace"] = workspace
        return try WorkspaceDocument(data: JSONSerialization.data(withJSONObject: root, options: [.sortedKeys]))
    }

    func testSharedKeyOfferIsBoundToExactlyTheDisplayedMachines() async throws {
        for kind in ["ssh_config", "machines_toml"] {
            let source = try fixture(sourceKind: kind) { workspace in
                var routes = workspace["routes"] as! [[String: Any]]
                routes[0]["credential_refs"] = ["selected-key"]
                workspace["routes"] = routes
            }
            let both = try WorkspaceExportSelection(workspace: source, groupIDs: ["both-group"])
            let one = try WorkspaceExportSelection(workspace: source, groupIDs: ["gpu-group"])
            let paths = ["selected-key": "~/.ssh/shared"]
            let offer = try XCTUnwrap(both.singleSSHKeyForSend(decisions: [:], loadedFingerprints: [], fileReferences: paths))
            let narrowed = try XCTUnwrap(one.singleSSHKeyForSend(decisions: [:], loadedFingerprints: [], fileReferences: paths))
            XCTAssertEqual(offer.file, narrowed.file)
            XCTAssertEqual(Set(offer.machineIDs), ["gpu", "build"])
            XCTAssertNotEqual(offer, narrowed)
        }
    }

    func testCertificateAuthorityPreviewAndSelectionPreserveDenialsAndOtherRequiredPolicy() async throws {
        let authority = try WorkspaceDocument.HostKey(algorithm: "ssh-ed25519",
            fingerprint: "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA")
        let other = try WorkspaceDocument.HostKey(algorithm: "ssh-ed25519",
            fingerprint: "SHA256:ERERERERERERERERERERERERERERERERERERERERERE")
        func fields(_ key: WorkspaceDocument.HostKey) -> [String: Any] {
            ["algorithm": key.algorithm, "fingerprint": key.fingerprint]
        }
        for mode in ["ready", "revoked", "required-revocation-policy"] {
            let source = try fixture { workspace in
                var routes = workspace["routes"] as! [[String: Any]]
                for index in routes.indices {
                    routes[index]["authentication_methods"] = ["password"]
                    routes[index]["credential_refs"] = []
                }
                workspace["routes"] = routes
                var trusts = workspace["host_trust"] as! [[String: Any]]
                for index in trusts.indices {
                    trusts[index]["pins"] = []
                    trusts[index]["certificate_authorities"] = [fields(authority)]
                    trusts[index]["required_capabilities"] = [WorkspaceDocument.hostCertificateCapability]
                }
                var detached = trusts.first { ($0["id"] as? String) == "trust" }!
                detached["id"] = "detached-policy"
                detached["certificate_authorities"] = [fields(other)]
                detached["revoked_keys"] = mode == "revoked" ? [fields(authority)] : []
                detached["required_capabilities"] = mode == "required-revocation-policy"
                    ? [WorkspaceDocument.hostCertificateCapability, "host.required_revocation_check"]
                    : [WorkspaceDocument.hostCertificateCapability]
                trusts.append(detached); workspace["host_trust"] = trusts
            }
            let selected = try WorkspaceExportSelection(workspace: source, groupIDs: ["build-group"])
            let trust = try XCTUnwrap(selected.workspace.hostTrust.first { $0.id == "trust" })
            XCTAssertEqual(trust.certificateAuthorities, [authority], "another record cannot extend the route's positive authority")
            XCTAssertTrue(selected.workspace.hostTrust.contains { $0.id == "detached-policy" })
            XCTAssertFalse(selected.workspace.hostTrust.contains { $0.id == "unused-trust" })
            let review = try selected.review(decisions: [:], loadedFingerprints: [])
            XCTAssertEqual(Set(review.blockedRouteIDs), mode == "ready" ? [] : ["route", "alternate"], mode)
            if mode == "ready" { XCTAssertFalse(review.findings.contains { $0.disposition == 1 }) }
            let sealed = try FTAG.seal(selected.archive(including: [], using: crypto), using: crypto)
            let decoded = try FTAG.open(sealed.envelope, code: sealed.code, using: crypto)
            let transferred = try XCTUnwrap(decoded.workspace.hostTrust.first { $0.id == "trust" })
            XCTAssertEqual(transferred.certificateAuthorities, [authority])
            let retained = try XCTUnwrap(decoded.workspace.hostTrust.first { $0.id == "detached-policy" })
            XCTAssertEqual(retained.certificateAuthorities, [other])
            if mode == "revoked" { XCTAssertEqual(retained.revokedKeys, [authority]) }
            if mode == "required-revocation-policy" {
                XCTAssertTrue(retained.requiredCapabilities.contains("host.required_revocation_check"))
            }
        }
    }

    func testSelectedGroupKeepsEveryRouteAndTransitiveHopInSourceOrder() async throws {
        let source = try fixture(), selection = try WorkspaceExportSelection(workspace: source, groupIDs: ["build-group"])
        let document = selection.workspace
        XCTAssertEqual(document.id, source.id); XCTAssertEqual(document.exporterID, source.exporterID)
        XCTAssertEqual(document.configurationRevision, "frozen-7"); XCTAssertEqual(document.exportSequence, 7)
        XCTAssertEqual(document.groups.map(\.id), ["build-group"])
        XCTAssertEqual(document.groups[0].machineOrder, ["build"]); XCTAssertTrue(document.groups[0].autoConnect)
        XCTAssertEqual(document.machines.map(\.id), ["build"])
        XCTAssertEqual(document.machines[0].routeIDs, ["route", "alternate"])
        XCTAssertEqual(document.routes.map(\.id), ["hop-two", "route", "hop-one", "alternate"])
        XCTAssertEqual(document.routes.first(where: { $0.id == "route" })?.credentialIDs, ["hop-key", "selected-key"])
        XCTAssertEqual(document.credentials.map(\.id), ["selected-key", "hop-key"])
        XCTAssertEqual(document.hostTrust.map(\.id), ["trust-two", "trust", "trust-one"])
        XCTAssertEqual(document.themes.map(\.id), ["theme"])
        XCTAssertEqual(document.initialGroupID, "build-group"); XCTAssertEqual(document.initialMachineID, "build")
        XCTAssertTrue(document.connectOnOpen, "connection intent stays inert public data")
        XCTAssertEqual(selection.identities.count, 1)
        XCTAssertEqual(selection.identities[0].credentialIDs, ["selected-key", "hop-key"])
        XCTAssertNil(document.raw.range(of: Data("unused.invalid".utf8)))
    }

    func testMultipleGroupsPreserveOrderAndExistingInitialSelection() async throws {
        let source = try fixture()
        let selection = try WorkspaceExportSelection(workspace: source, groupIDs: ["both-group", "gpu-group"])
        XCTAssertEqual(selection.workspace.groups.map(\.id), ["gpu-group", "both-group"])
        XCTAssertEqual(selection.workspace.groups[1].machineOrder, ["gpu", "build"])
        XCTAssertEqual(selection.workspace.initialGroupID, "gpu-group"); XCTAssertEqual(selection.workspace.initialMachineID, "gpu")
        XCTAssertEqual(selection.workspace.raw, try WorkspaceExportSelection(workspace: source, groupIDs: ["gpu-group", "both-group"]).workspace.raw)
        XCTAssertThrowsError(try WorkspaceExportSelection(workspace: source, groupIDs: []))
        XCTAssertThrowsError(try WorkspaceExportSelection(workspace: source, groupIDs: ["unknown"]))
        XCTAssertThrowsError(try WorkspaceExportSelection(workspace: source, groupIDs: ["empty-group"]))
    }

    func testSubsetTransfersOnlySelectedMachinesAndRequiredKeysThroughQRAndImport() async throws {
        let (key, fingerprint) = try sampleKey(using: crypto)
        let source = try fixture(fingerprint: fingerprint)
        let selection = try WorkspaceExportSelection(workspace: source,
            groupIDs: ["gpu-group", "both-group"], machineIDs: ["build"])
        XCTAssertEqual(selection.workspace.groups.map(\.machineOrder), [[], ["build"]])
        XCTAssertEqual(selection.workspace.initialGroupID, "both-group")
        XCTAssertEqual(selection.workspace.initialMachineID, "build")
        XCTAssertEqual(selection.identities.map(\.fingerprint), [fingerprint])
        XCTAssertEqual(selection.identities[0].credentialIDs, ["selected-key", "hop-key"])
        let archive = try selection.archive(decisions: [fingerprint: .includePrivateKey], keys: [key],
            bundleID: "selected-machine-transfer", using: crypto)
        let sealed = try FTAG.seal(archive, using: crypto)
        let sender = try OpticalSender(envelope: sealed.envelope, using: crypto)
        let first = try OpticalFrame(text: sender.frame(page: 0, sequence: 1, using: crypto))
        var receiver = OpticalReceiver(selecting: first)
        for page in (0..<sender.identity.pageCount).reversed() {
            for sequence in (1...(try sender.sourcePartCount(page: page))).reversed() {
                let frame = try OpticalFrame(text: sender.frame(page: page, sequence: UInt32(sequence), using: crypto))
                try receiver.receive(frame, using: crypto)
            }
        }
        let received = try receiver.envelope(using: crypto)
        XCTAssertEqual(received, sealed.envelope)
        let restored = try FTAG.open(received, code: sealed.code, using: crypto)
        let vault = StoreTestVault(), store = WorkspaceStore(persistence: StoreTestPersistence(), vault: vault)
        let receipt = try await store.install(restored, envelopeDigest: crypto.sha256(received),
            expectedRevision: nil, sourceAndContentsConfirmed: true)
        let installed = try receipt.workspace.document()
        XCTAssertEqual(installed.machines.map(\.id), ["build"])
        XCTAssertEqual(installed.routes.map(\.id), ["hop-two", "route", "hop-one", "alternate"])
        XCTAssertEqual(installed.groups.map(\.machineOrder), [[], ["build"]])
        XCTAssertEqual(restored.keys.map(\.credentialID), ["selected-key"])
        XCTAssertEqual(Set(receipt.workspace.bindings.map(\.credentialID)), ["selected-key", "hop-key"])
        XCTAssertTrue(receipt.workspace.connectLater)
        XCTAssertNil(installed.raw.range(of: Data("unused.invalid".utf8)))
    }

    func testMachineSubsetKeepsSameEndpointDenialsAndRequiredSourceFindings() async throws {
        let source = try fixture { workspace in
            var trusts = workspace["host_trust"] as! [[String: Any]], detached = trusts[2]
            detached["id"] = "detached-negative"
            detached["revoked_keys"] = detached["pins"]
            detached["required_capabilities"] = ["ssh.fresh_revocation"]
            trusts.append(detached); workspace["host_trust"] = trusts
        }
        let findings: [AirGapArchive.Portability] = [
            .init(entityID: "hop-one", setting: "source.required", disposition: 1, reason: "A mandatory jump setting needs support."),
            .init(entityID: "unused-route", setting: "source.required", disposition: 1, reason: "An excluded destination needs support.")
        ]
        let selected = try WorkspaceExportSelection(workspace: source,
            groupIDs: ["both-group"], machineIDs: ["build"], findings: findings)
        XCTAssertTrue(selected.workspace.hostTrust.contains { $0.id == "detached-negative" })
        let choices = Dictionary(uniqueKeysWithValues: selected.identities.map {
            ($0.fingerprint, WorkspaceExportSelection.IdentityDecision.keepReferenceOnly)
        })
        let archive = try selected.archive(decisions: choices, keys: [], bundleID: "machine-policy", using: crypto)
        XCTAssertTrue(archive.portability.contains(findings[0]))
        XCTAssertFalse(archive.portability.contains(findings[1]))
        let readiness = try archive.workspace.readiness(forRouteID: "route",
            availableCredentialIDs: Set(archive.workspace.credentials.map(\.id)),
            reviewedTrustIDs: Set(archive.workspace.hostTrust.map(\.id)), support: support)
        XCTAssertTrue(readiness.issues.contains(.hostIdentityRevoked))
        XCTAssertTrue(readiness.issues.contains(.unsupportedRequirement))
        let publicDocument = try selected.publicDocument(bundleID: "machine-public-policy")
        XCTAssertTrue(try XCTUnwrap(publicDocument.routes.first { $0.id == "route" })
            .requiredCapabilities.contains("source.unresolved_required_policy"))
    }

    func testPruningCannotEraseSameScopeNegativeTrustOrMandatoryExtension() async throws {
        let source = try fixture { workspace in
            var trusts = workspace["host_trust"] as! [[String: Any]], detached = trusts[2]
            detached["id"] = "detached-negative"; detached["revoked_keys"] = detached["pins"]
            detached["extensions"] = ["org.example.krl": ["required": true, "opaque_private": "removed"]]
            trusts.append(detached); workspace["host_trust"] = trusts
        }
        let selection = try WorkspaceExportSelection(workspace: source, groupIDs: ["build-group"])
        let document = selection.workspace, fingerprint = selection.identities[0].fingerprint
        XCTAssertTrue(document.hostTrust.contains(where: { $0.id == "detached-negative" }))
        let readiness = try document.readiness(forRouteID: "route", availableCredentialIDs: Set(document.credentials.map(\.id)),
            reviewedTrustIDs: Set(document.hostTrust.map(\.id)), support: support)
        XCTAssertTrue(readiness.issues.contains(.hostIdentityRevoked)); XCTAssertTrue(readiness.issues.contains(.unsupportedRequirement))
        let reviewed = try selection.review(decisions: [fingerprint: .keepReferenceOnly], loadedFingerprints: [])
        XCTAssertTrue(reviewed.blockedRouteIDs.contains("route"))
        let archive = try selection.archive(decisions: [fingerprint: .keepReferenceOnly], keys: [], bundleID: "narrower-export", using: crypto)
        XCTAssertTrue(archive.portability.contains(where: { $0.entityID == "route" && $0.disposition == 1 }))
        XCTAssertNil(archive.workspace.raw.range(of: Data("opaque_private".utf8)))
        XCTAssertEqual(archive.workspace.hostTrust.last?.requiredPolicyRequirements, ["extension:org.example.krl"])
    }

    func testCanonicalIdentityConsentDeduplicatesAndRebindsAnUnselectedSourceAlias() async throws {
        let (key, fingerprint) = try sampleKey(using: crypto)
        let source = try fixture(fingerprint: fingerprint), selection = try WorkspaceExportSelection(workspace: source, groupIDs: ["build-group"])
        XCTAssertFalse(selection.workspace.credentials.contains(where: { $0.id == key.credentialID }))
        let archive = try selection.archive(decisions: [fingerprint: .includePrivateKey], keys: [key], bundleID: "selected-export", using: crypto)
        XCTAssertEqual(archive.keys.count, 1); XCTAssertEqual(archive.keys[0].credentialID, "selected-key")
        XCTAssertEqual(archive.keys[0].publicBlob, key.publicBlob)
        XCTAssertEqual(archive.workspace.bundleID, "selected-export")
        XCTAssertEqual(archive.workspace.id, source.id)
        XCTAssertNil(archive.workspace.raw.range(of: key.container))
        XCTAssertTrue(archive.portability.isEmpty)
        let sealed = try FTAG.seal(archive, using: crypto), decoded = try FTAG.open(sealed.envelope, code: sealed.code, using: crypto)
        XCTAssertEqual(decoded.workspace.raw, archive.workspace.raw)
        XCTAssertEqual(decoded.keys[0].container, key.container)
        XCTAssertEqual(decoded.workspace.routes.first(where: { $0.id == "route" })?.credentialIDs, ["hop-key", "selected-key"])
    }

    func testEveryIdentityNeedsExplicitDecisionAndActualApprovedKeyMaterial() async throws {
        let (key, fingerprint) = try sampleKey(using: crypto)
        let selection = try WorkspaceExportSelection(workspace: fixture(fingerprint: fingerprint), groupIDs: ["build-group"])
        XCTAssertFalse(try selection.review(decisions: [:], loadedFingerprints: []).canPrepare)
        XCTAssertEqual(try selection.review(decisions: [fingerprint: .includePrivateKey], loadedFingerprints: []).missingApprovedKeyCount, 1)
        XCTAssertThrowsError(try selection.archive(decisions: [:], keys: [], bundleID: "candidate", using: crypto))
        XCTAssertThrowsError(try selection.archive(decisions: [fingerprint: .includePrivateKey], keys: [], bundleID: "candidate", using: crypto))
        XCTAssertThrowsError(try selection.archive(decisions: [fingerprint: .keepReferenceOnly], keys: [key], bundleID: "candidate", using: crypto))
        XCTAssertThrowsError(try selection.archive(decisions: [fingerprint: .includePrivateKey], keys: [key, key], bundleID: "candidate", using: crypto))
        XCTAssertThrowsError(try selection.archive(decisions: [fingerprint: .includePrivateKey], keys: [key], bundleID: selection.workspace.bundleID, using: crypto))
        XCTAssertThrowsError(try selection.review(decisions: ["unselected": .keepReferenceOnly], loadedFingerprints: []))
        let forged = PrivateKeyRecord(credentialID: key.credentialID, container: key.container, publicBlob: Data(repeating: 0, count: key.publicBlob.count))
        XCTAssertThrowsError(try selection.archive(decisions: [fingerprint: .includePrivateKey], keys: [forged], bundleID: "candidate", using: crypto))
    }

    func testOmittedIdentitiesHaveConcreteFindingsAndCanUseExistingPhoneKeys() async throws {
        let selection = try WorkspaceExportSelection(workspace: fixture(), groupIDs: ["build-group"])
        let fingerprint = selection.identities[0].fingerprint
        let review = try selection.review(decisions: [fingerprint: .keepReferenceOnly], loadedFingerprints: [])
        XCTAssertTrue(review.canPrepare); XCTAssertEqual(review.omittedIdentityCount, 1)
        XCTAssertEqual(Set(review.missingIdentityRouteIDs), Set(selection.workspace.routes.map(\.id)))
        let archive = try selection.archive(decisions: [fingerprint: .keepReferenceOnly], keys: [], bundleID: "reference-only", using: crypto)
        XCTAssertTrue(archive.keys.isEmpty)
        XCTAssertEqual(archive.portability.filter { $0.setting == "private_identity" }.map(\.entityID), ["selected-key", "hop-key"])
        XCTAssertTrue(archive.portability.allSatisfy { $0.disposition == 0 })
        let document = archive.workspace
        XCTAssertTrue(try document.readiness(forRouteID: "route", availableCredentialIDs: Set(document.credentials.map(\.id)),
            reviewedTrustIDs: Set(document.hostTrust.map(\.id)), support: support).isLocallyReady)
        let persisted = try AirGapArchive(data: archive.encoded(), using: crypto)
        XCTAssertEqual(persisted.portability.map(\.reason), archive.portability.map(\.reason))
    }

    func testInteractivePolicyDoesNotBecomeAFalseMissingKeyBlocker() async throws {
        var root = try JSONSerialization.jsonObject(with: sampleManifest()) as! [String: Any]
        var workspace = root["workspace"] as! [String: Any], routes = workspace["routes"] as! [[String: Any]]
        routes[0]["authentication_methods"] = ["publickey", "keyboard-interactive"]
        workspace["routes"] = routes; root["workspace"] = workspace
        let selection = try WorkspaceExportSelection(workspace: WorkspaceDocument(data: JSONSerialization.data(withJSONObject: root)), groupIDs: ["group"])
        let reviewed = try selection.review(decisions: [selection.identities[0].fingerprint: .keepReferenceOnly], loadedFingerprints: [])
        XCTAssertTrue(reviewed.missingIdentityRouteIDs.isEmpty)
        XCTAssertTrue(reviewed.blockedRouteIDs.isEmpty)
        XCTAssertEqual(reviewed.findings.map(\.setting), ["private_identity"])
    }

    func testOmittedCredentialPolicyStaysVisibleWithoutBlockingAUsableAlternative() async throws {
        var root = try JSONSerialization.jsonObject(with: sampleManifest()) as! [String: Any]
        var workspace = root["workspace"] as! [String: Any]
        var credentials = workspace["credentials"] as! [[String: Any]], routes = workspace["routes"] as! [[String: Any]]
        credentials[0]["required_capabilities"] = ["ssh.user_certificate"]
        workspace["credentials"] = credentials; root["workspace"] = workspace
        let source = try WorkspaceDocument(data: JSONSerialization.data(withJSONObject: root))
        var selection = try WorkspaceExportSelection(workspace: source, groupIDs: ["group"])
        var choices = Dictionary(uniqueKeysWithValues: selection.identities.map { ($0.fingerprint, WorkspaceExportSelection.IdentityDecision.keepReferenceOnly) })
        let blocked = try selection.review(decisions: choices, loadedFingerprints: [])
        XCTAssertEqual(blocked.blockedRouteIDs, ["route"])
        XCTAssertTrue(blocked.findings.contains(where: { $0.entityID == "key" && $0.setting == "credential_policy" && $0.disposition == 0 }))

        var alternative = credentials[0]; alternative["id"] = "alternative"
        alternative.removeValue(forKey: "required_capabilities")
        alternative["public_fingerprint"] = "SHA256:ERERERERERERERERERERERERERERERERERERERERERE"
        credentials.append(alternative); routes[0]["credential_refs"] = ["key", "alternative"]
        workspace["credentials"] = credentials; workspace["routes"] = routes; root["workspace"] = workspace
        selection = try WorkspaceExportSelection(workspace: WorkspaceDocument(data: JSONSerialization.data(withJSONObject: root)), groupIDs: ["group"])
        choices = Dictionary(uniqueKeysWithValues: selection.identities.map { ($0.fingerprint, .keepReferenceOnly) })
        let alternativeReview = try selection.review(decisions: choices, loadedFingerprints: [])
        XCTAssertTrue(alternativeReview.blockedRouteIDs.isEmpty)
        XCTAssertEqual(alternativeReview.missingIdentityRouteIDs, ["route"])
    }

    func testSourceFindingsSurviveSelectedEncryptedAndPublicExports() async throws {
        let source = try fixture()
        let findings: [AirGapArchive.Portability] = [
            .init(entityID: "hop-one", setting: "ssh_config.proxy", disposition: 1, reason: "The source proxy requires a supported adapter."),
            .init(entityID: "unused-route", setting: "ssh_config.omission", disposition: 0, reason: "This route is outside the selected group."),
            .init(entityID: source.id, setting: "ssh_config.source_scope", disposition: 0, reason: "A passive configuration snapshot.")
        ]
        let selection = try WorkspaceExportSelection(workspace: source, groupIDs: ["build-group"], findings: findings)
        let choices = Dictionary(uniqueKeysWithValues: selection.identities.map {
            ($0.fingerprint, WorkspaceExportSelection.IdentityDecision.keepReferenceOnly)
        })
        let review = try selection.review(decisions: choices, loadedFingerprints: [])
        XCTAssertTrue(review.blockedRouteIDs.contains("hop-one"))
        XCTAssertTrue(review.blockedRouteIDs.contains("route"))
        XCTAssertFalse(review.blockedRouteIDs.contains("hop-two"))
        XCTAssertFalse(review.blockedRouteIDs.contains("alternate"))
        XCTAssertFalse(review.findings.contains { $0.entityID == "unused-route" })
        let archive = try selection.archive(decisions: choices, keys: [], bundleID: "source-encrypted", using: crypto)
        let export = try FTAG.seal(archive, using: crypto)
        let restored = try FTAG.open(export.envelope, code: export.code, using: crypto)
        XCTAssertTrue(restored.portability.contains(findings[0]))
        XCTAssertTrue(restored.portability.contains(findings[2]))
        let publicDocument = try selection.publicDocument(bundleID: "source-public")
        XCTAssertEqual(publicDocument.id, source.id)
        XCTAssertNotEqual(publicDocument.bundleID, archive.workspace.bundleID)
        for id in ["hop-one", "route"] {
            XCTAssertTrue(try XCTUnwrap(publicDocument.routes.first { $0.id == id }).requiredCapabilities.contains("source.unresolved_required_policy"))
        }
        for id in ["hop-two", "alternate"] {
            XCTAssertFalse(try XCTUnwrap(publicDocument.routes.first { $0.id == id }).requiredCapabilities.contains("source.unresolved_required_policy"))
        }
        XCTAssertThrowsError(try selection.publicDocument(bundleID: source.bundleID))
    }

    func testSourceReportsAreValidatedBeforeFilteringAndCannotDemoteBlockers() async throws {
        let source = try fixture { workspace in
            var routes = workspace["routes"] as! [[String: Any]]
            let index = routes.firstIndex { $0["id"] as? String == "alternate" }!
            routes[index]["required_capabilities"] = ["ssh.test_required_policy"]
            workspace["routes"] = routes
        }
        let unknown = AirGapArchive.Portability(entityID: "missing", setting: "source.policy", disposition: 1, reason: "Unresolved policy.")
        XCTAssertThrowsError(try WorkspaceExportSelection(workspace: source, groupIDs: ["build-group"], findings: [unknown]))
        let advisory = AirGapArchive.Portability(entityID: "alternate", setting: "route_readiness", disposition: 0, reason: "Claimed informational only.")
        let selection = try WorkspaceExportSelection(workspace: source, groupIDs: ["build-group"], findings: [advisory])
        let review = try selection.review(decisions: [:], loadedFingerprints: [])
        XCTAssertTrue(review.blockedRouteIDs.contains("alternate"))
        XCTAssertFalse(review.blockedRouteIDs.contains("route"))
        let derived = try XCTUnwrap(review.findings.first { $0.entityID == advisory.entityID && $0.setting == advisory.setting })
        XCTAssertEqual(derived.disposition, 1)
        XCTAssertNotEqual(derived.reason, advisory.reason)
        XCTAssertEqual(review.findings.filter { $0.entityID == advisory.entityID && $0.setting == advisory.setting }.count, 1)
    }

    func testMissingDestinationSessionPolicyDoesNotDemandAPTYForTransitHops() async throws {
        var root = try StrictJSON.decode(fixture().raw).object()
        var content = try root.required("workspace").object()
        content["routes"] = .array(try content.required("routes").array().map { value in
            var route = try value.object()
            if try ["route", "hop-one", "hop-two"].contains(route.text("id")) { route.removeValue(forKey: "session_creation") }
            return .object(route)
        })
        root["workspace"] = .object(content)
        let selection = try WorkspaceExportSelection(workspace: WorkspaceDocument(data: StrictJSON.encode(.object(root))), groupIDs: ["build-group"])
        let review = try selection.review(decisions: [:], loadedFingerprints: [])
        XCTAssertTrue(review.blockedRouteIDs.contains("route"))
        XCTAssertFalse(review.blockedRouteIDs.contains("hop-one"))
        XCTAssertFalse(review.blockedRouteIDs.contains("hop-two"))
        XCTAssertFalse(review.blockedRouteIDs.contains("alternate"))
    }

    func testPhonePreviewAndInstalledReadinessAllowAPermittedAlternativeCandidate() async throws {
        let (key, fingerprint) = try sampleKey(using: crypto)
        var root = try JSONSerialization.jsonObject(with: sampleManifest()) as! [String: Any]
        var content = root["workspace"] as! [String: Any]
        var credentials = content["credentials"] as! [[String: Any]], routes = content["routes"] as! [[String: Any]]
        credentials[0]["required_capabilities"] = ["ssh.user_certificate"]
        var alternative = credentials[0]
        alternative["id"] = "permitted"; alternative["public_fingerprint"] = fingerprint
        alternative.removeValue(forKey: "required_capabilities")
        credentials.append(alternative); routes[0]["credential_refs"] = ["key", "permitted"]
        content["credentials"] = credentials; content["routes"] = routes; root["workspace"] = content
        let document = try WorkspaceDocument(data: JSONSerialization.data(withJSONObject: root))
        let selection = try WorkspaceExportSelection(workspace: document, groupIDs: ["group"])
        let choices = Dictionary(uniqueKeysWithValues: selection.identities.map {
            ($0.fingerprint, $0.fingerprint == fingerprint
                ? WorkspaceExportSelection.IdentityDecision.includePrivateKey : .keepReferenceOnly)
        })
        let included = PrivateKeyRecord(credentialID: "permitted", container: key.container, publicBlob: key.publicBlob)
        let archive = try selection.archive(decisions: choices, keys: [included], bundleID: "permitted-export", using: crypto)
        let sealed = try FTAG.seal(archive, using: crypto)
        let transferred = try FTAG.open(sealed.envelope, code: sealed.code, using: crypto)
        XCTAssertEqual(transferred.workspace.credentials.first?.requiredCapabilities, ["ssh.user_certificate"])
        XCTAssertTrue(transferred.portability.contains(where: { $0.entityID == "key" && $0.setting == "credential_policy" && $0.disposition == 0 }))
        let store = WorkspaceStore(persistence: StoreTestPersistence(), vault: StoreTestVault())
        let digest = crypto.sha256(sealed.envelope)
        let preview = try await store.previewImport(transferred, envelopeDigest: digest, support: support)
        XCTAssertTrue(try XCTUnwrap(preview.routes.first).isLocallyReady)
        XCTAssertEqual(preview.routes.first?.usableCredentialIDs, ["permitted"])
        let installed = try await store.install(transferred, envelopeDigest: digest, expectedRevision: nil,
            sourceAndContentsConfirmed: true)
        let readiness = try await store.routeReadiness(workspaceID: installed.workspace.id, support: support)
        XCTAssertTrue(try XCTUnwrap(readiness.first).isLocallyReady)
        XCTAssertEqual(readiness.first?.usableCredentialIDs, ["permitted"])

        // Losing the policy-free alternative still blocks the whole route, and
        // the exported finding reaches the phone with that required disposition.
        credentials[1]["required_capabilities"] = ["ssh.user_certificate"]
        content["credentials"] = credentials; root["workspace"] = content
        let blockedSelection = try WorkspaceExportSelection(
            workspace: WorkspaceDocument(data: JSONSerialization.data(withJSONObject: root)), groupIDs: ["group"])
        let blockedArchive = try blockedSelection.archive(decisions: choices, keys: [included],
            bundleID: "all-candidates-blocked", using: crypto)
        XCTAssertTrue(blockedArchive.portability.contains(where: { $0.entityID == "route" && $0.setting == "route_readiness" && $0.disposition == 1 }))
        let blockedPreview = try await store.previewImport(blockedArchive, envelopeDigest: Data(repeating: 9, count: 32), support: support)
        XCTAssertTrue(try XCTUnwrap(blockedPreview.routes.first).issues.contains(.unsupportedRequirement))
    }
}
