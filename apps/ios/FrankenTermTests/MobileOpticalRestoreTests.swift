import XCTest
import ImageIO
import UIKit
@preconcurrency import AVFoundation
import FrankenTermSSHIntegration
@testable import FrankenTermKit
@testable import FrankenTerm

@MainActor
final class MobileOpticalRestoreTests: XCTestCase {
    private func workspaceArchive(paddingBytes: Int = 0, pinned: Bool = false) throws -> AirGapArchive {
        let pins = pinned ? [["algorithm": "ssh-ed25519", "fingerprint": "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"]] : []
        let theme: [String: Any] = ["id": "t", "name": "Theme", "foreground": "#FFFFFF", "background": "#000000",
            "accent": "#4080FF", "ansi": Array(repeating: "#808080", count: 16), "cursor_foreground": "#000000",
            "cursor_background": "#FFFFFF", "cursor_border": "#FFFFFF", "selection_foreground": "#FFFFFF", "selection_background": "#345D91"]
        let workspace: [String: Any] = [
            "id": "w", "name": "Camera handoff", "groups": [["id": "g", "name": "Machines", "machine_order": ["m"]]],
            "machines": [["id": "m", "name": "Mac", "theme_ref": "t", "route_refs": ["r"], "preferred_route_ref": "r", "auto_connect": false]],
            "routes": [["id": "r", "mode": "direct_ssh", "host": "camera.invalid", "port": 22, "user": "tester",
                        "credential_refs": [], "authentication_methods": ["password"], "host_trust_ref": "h", "jump_routes": [], "session_creation": "manual"]],
            "credentials": [], "themes": [theme], "host_trust": [["id": "h", "host": "camera.invalid", "port": 22, "pins": pins, "revoked_keys": []]],
            "preferences": ["initial_group_ref": "g", "initial_machine_ref": "m", "connect_on_open": false]]
        var data = try JSONSerialization.data(withJSONObject: ["format": "ftworkspace", "version": 1, "bundle_id": "camera",
            "source": ["exporter_id": "camera"], "required_capabilities": [], "workspace": workspace])
        // JSON whitespace lets the recording tests span two optical pages.
        data.append(Data(repeating: 0x20, count: paddingBytes))
        return try AirGapArchive(workspace: WorkspaceDocument(data: data), keys: [], using: AppleCryptography())
    }

    private func sealedWorkspace() throws -> FTAG.Export {
        try FTAG.seal(workspaceArchive(), using: AppleCryptography())
    }

    private func receivingModel(persistence: StoreTestPersistence = StoreTestPersistence(),
                                scanRecovery: OpticalDecoderRecovery<AppleCryptography>? = nil,
                                verifiedScanRecovery: OpticalScanRecovery<AppleCryptography>? = nil) async -> MobileWorkspaceModel {
        let store = WorkspaceStore(persistence: persistence, vault: AppleWorkspaceVault())
        let restore = OfflineRestore(using: AppleCryptography(), store: store, networkActivity: WorkspaceNetworkActivity(),
                                     routeSupport: WorkspaceNativeSSHAuthentication.routeSupport)
        let defaults = UserDefaults(suiteName: UUID().uuidString)!
        let model = MobileWorkspaceModel(restore: restore, store: store, navigationDefaults: defaults,
                                         scanRecovery: scanRecovery, verifiedScanRecovery: verifiedScanRecovery)
        model.active = true; model.setRestoreVisible(true)
        await model.restoreSettled()
        model.cameraRequested = true
        return model
    }

    private func waitForAction(_ model: MobileWorkspaceModel) async throws {
        for _ in 0..<400 where model.busy { try await Task.sleep(for: .milliseconds(5)) }
        XCTAssertFalse(model.busy)
    }

    private func transferForThisPhone(_ model: MobileWorkspaceModel) async throws -> Data {
        model.requestRecipient()
        try await waitForAction(model)
        let request = try XCTUnwrap(model.state?.recipientRequest)
        return try FTAG.seal(workspaceArchive(), recipient: request,
                             confirmedRequestDigest: request.digest(using: AppleCryptography()), using: AppleCryptography())
    }

    private func saveVerifiedScan(in recovery: OpticalScanRecovery<AppleCryptography>) async throws -> OpticalScanRecoveryReview {
        let crypto = AppleCryptography(), exported = try sealedWorkspace()
        let sender = try OpticalSender(envelope: exported.envelope, using: crypto)
        XCTAssertEqual(sender.identity.pageCount, 1)
        let checkpoint = try OpticalScanCheckpoint(identity: sender.identity, pages: [0: exported.envelope],
            pageDigests: [0: crypto.sha256(exported.envelope)], using: crypto)
        _ = try await recovery.beginSaving(checkpoint, confirmedByUser: true)
        let reviewed = try await recovery.review()
        return try XCTUnwrap(reviewed)
    }

    private func startSavingPartialScan(in model: MobileWorkspaceModel) async throws -> OpticalSender {
        let crypto = AppleCryptography(), exported = try sealedWorkspace()
        let sender = try OpticalSender(envelope: exported.envelope, using: crypto)
        let first = try OpticalFrame(text: sender.frame(page: 0, sequence: 1, using: crypto))
        var receiver = OpticalReceiver(selecting: first)
        try receiver.receive(first, using: crypto)
        let checkpoint = try receiver.decoderCheckpoint(using: crypto)
        model.run { restore, state in
            try await restore.acceptDecoderCheckpoint(checkpoint, generation: state.generation)
        }
        try await waitForAction(model)
        let state = try XCTUnwrap(model.state)
        XCTAssertEqual(state.phase, .collecting)
        XCTAssertEqual(state.receivedParts, 1)
        model.saveScanProgress(generation: state.generation, identity: sender.identity, replacing: nil)
        try await waitForAction(model)
        XCTAssertTrue(model.isSavingScanProgress)
        return sender
    }

    func testDiscardingOlderVerifiedScanKeepsPartialWriterAndTrailingSave() async throws {
        let crypto = AppleCryptography()
        let decoder = OpticalDecoderRecovery(persistence: StoreTestPersistence(), using: crypto)
        let verified = OpticalScanRecovery(persistence: StoreTestPersistence(), using: crypto)
        let earlier = try await saveVerifiedScan(in: verified)
        let model = await receivingModel(scanRecovery: decoder, verifiedScanRecovery: verified)
        let sender = try await startSavingPartialScan(in: model)
        XCTAssertNotEqual(sender.identity, earlier.identity)

        model.observed(try sender.frame(page: 0, sequence: 2, using: crypto), cameraGeneration: model.cameraGeneration)
        for _ in 0..<200 where model.state?.receivedParts != 2 { try await Task.sleep(for: .milliseconds(5)) }
        XCTAssertEqual(model.state?.receivedParts, 2)
        let before = try await decoder.review()
        XCTAssertEqual(before?.receivedParts, 1, "The trailing save should still be pending")

        model.discardSavedScan(.verified(earlier))
        try await waitForAction(model)
        XCTAssertTrue(model.isSavingScanProgress)
        let legacy = try await verified.review()
        XCTAssertNil(legacy)
        var saved = try await decoder.review()
        for _ in 0..<350 where saved?.receivedParts != 2 {
            try await Task.sleep(for: .milliseconds(10))
            saved = try await decoder.review()
        }
        XCTAssertEqual(saved?.receivedParts, 2)
        XCTAssertEqual(saved?.identity, sender.identity)
        model.setRestoreVisible(false)
        await model.restoreSettled()
    }

    func testStaleDiscardKeepsNewerPartialWriterAndCurrentDiscardRetiresIt() async throws {
        let crypto = AppleCryptography()
        let decoder = OpticalDecoderRecovery(persistence: StoreTestPersistence(), using: crypto)
        let model = await receivingModel(scanRecovery: decoder)
        let sender = try await startSavingPartialScan(in: model)
        let old = try await decoder.review()
        let reviewed = try XCTUnwrap(old)
        let frame = try sender.frame(page: 0, sequence: 2, using: crypto)
        model.run { restore, state in try await restore.observe(frame, generation: state.generation) }
        try await waitForAction(model)

        model.discardSavedScan(.partial(reviewed))
        try await waitForAction(model)
        XCTAssertTrue(model.isSavingScanProgress)
        let current = try await decoder.review()
        XCTAssertEqual(current?.receivedParts, 2)
        XCTAssertNotNil(model.scanProgressMessage)

        model.discardSavedScan(.partial(try XCTUnwrap(current)))
        try await waitForAction(model)
        XCTAssertFalse(model.isSavingScanProgress)
        let discarded = try await decoder.review()
        XCTAssertNil(discarded)
        model.setRestoreVisible(false)
        await model.restoreSettled()
    }

    func testVerifiedScanCanBeDiscardedWithoutDecoderStorage() async throws {
        let verified = OpticalScanRecovery(persistence: StoreTestPersistence(), using: AppleCryptography())
        let earlier = try await saveVerifiedScan(in: verified)
        let model = await receivingModel(verifiedScanRecovery: verified)
        model.discardSavedScan(.verified(earlier))
        try await waitForAction(model)
        let remaining = try await verified.review()
        XCTAssertNil(remaining)
        model.setRestoreVisible(false)
        await model.restoreSettled()
    }

    func testMatchingRecipientOpensReviewAndRequiresExplicitResumeAfterSuspension() async throws {
        let persistence = StoreTestPersistence()
        let model = await receivingModel(persistence: persistence)
        let envelope = try await transferForThisPhone(model)
        let file = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString).appendingPathExtension("ftairgap")
        try envelope.write(to: file)
        defer { try? FileManager.default.removeItem(at: file) }
        model.importFile(file)
        await model.restoreSettled()
        for _ in 0..<400 where model.state?.review == nil && model.message == nil {
            try await Task.sleep(for: .milliseconds(5))
        }
        try await waitForAction(model)
        XCTAssertFalse(model.hasPendingImport)
        let review = try XCTUnwrap(model.state?.review, "File import stopped in \(String(describing: model.state?.phase)).")
        XCTAssertEqual(review.document.machines.map(\.name), ["Mac"])
        XCTAssertFalse(model.cameraRequested)

        model.run { restore, _ in await restore.suspend() }
        try await waitForAction(model)
        model.run { restore, _ in await restore.resume() }
        try await waitForAction(model)
        XCTAssertEqual(model.state?.requiresRecipientResume, true)
        XCTAssertNil(model.state?.review)

        model.resumeRecipientRequest()
        try await waitForAction(model)
        XCTAssertEqual(model.state?.phase, .review)
        XCTAssertNil(persistence.bytes(.catalog))
        XCTAssertNil(persistence.bytes(.journal))
        model.setRestoreVisible(false)
        await model.restoreSettled()
    }

    func testScannedRecipientOpensReviewWithoutAnUnlockTap() async throws {
        let model = await receivingModel()
        let envelope = try await transferForThisPhone(model)
        let crypto = AppleCryptography()
        let sender = try OpticalSender(envelope: envelope, using: crypto)
        model.cameraRequested = true
        let camera = model.cameraGeneration
        let parts = try sender.sourcePartCount(page: 0)
        for _ in 0..<3 {
            for part in 1...parts {
                model.observed(try sender.frame(page: 0, sequence: UInt32(part), using: crypto), cameraGeneration: camera)
                try await Task.sleep(for: .milliseconds(55))
            }
            if model.state?.phase == .review { break }
        }
        for _ in 0..<400 where model.state?.phase != .review { try await Task.sleep(for: .milliseconds(5)) }
        let review = try XCTUnwrap(model.state?.review, "Scan stopped in \(String(describing: model.state?.phase)).")
        XCTAssertEqual(review.document.machines.map(\.name), ["Mac"])
        XCTAssertFalse(model.cameraRequested)
        model.setRestoreVisible(false)
        await model.restoreSettled()
    }

    func testDamagedRecipientTransferReportsFailureOnceUntilRetried() async throws {
        let model = await receivingModel()
        var bytes = try await transferForThisPhone(model)
        bytes[bytes.count - 1] ^= 1
        let damaged = bytes
        model.run { restore, state in try await restore.acceptEncryptedFile(damaged, generation: state.generation) }
        try await waitForAction(model)
        XCTAssertEqual(model.state?.phase, .locked)
        XCTAssertNotNil(model.message)
        XCTAssertNil(model.state?.review)

        model.run { restore, _ in await restore.status() }
        try await waitForAction(model)
        XCTAssertNil(model.message, "Refreshing the same transfer must not start another decryption attempt.")
        model.setRestoreVisible(false)
        await model.restoreSettled()
    }

    private func deliverTransfer(_ sealed: FTAG.Export, to model: MobileWorkspaceModel, codeFirst: Bool) async throws {
        let crypto = AppleCryptography(), sender = try OpticalSender(envelope: sealed.envelope, using: crypto)
        let code = TransferCodeFrame.text(envelopeDigest: sender.identity.envelopeDigest, code: sealed.code.reveal(using: crypto))
        let generation = model.cameraGeneration
        let foreign = TransferCodeFrame.text(envelopeDigest: Data(repeating: 0xFF, count: 32), code: sealed.code.reveal(using: crypto))
        model.observed(codeFirst ? code : foreign, cameraGeneration: generation)
        for _ in 0..<3 {
            for index in 1...(try sender.sourcePartCount(page: 0)) {
                model.observed(try sender.frame(page: 0, sequence: UInt32(index), using: crypto), cameraGeneration: generation)
                try await Task.sleep(for: .milliseconds(55))
            }
            if model.state?.phase == .locked || model.state?.phase == .review { break }
        }
        if !codeFirst {
            XCTAssertEqual(model.state?.phase, .locked)
            XCTAssertTrue(model.cameraRequested, "An unrelated code must not turn off the camera.")
            model.observed(foreign, cameraGeneration: generation)
            model.observed(code, cameraGeneration: generation)
        }
        for _ in 0..<200 where model.state?.phase != .review { try await Task.sleep(for: .milliseconds(10)) }
        XCTAssertEqual(model.state?.review?.document.name, "Camera handoff")
        XCTAssertFalse(model.cameraRequested)
        XCTAssertNotEqual(model.cameraGeneration, generation)
        XCTAssertNil(model.state?.receipt)
    }

    func testOneScanUnlocksInEitherOrderAndRetiresTheMountedCameraBeforeReview() async throws {
        let sealed = try sealedWorkspace()
        for codeFirst in [true, false] {
            let model = await receivingModel()
            let controller = OpticalCamera.Coordinator(onCode: { _ in }, onError: { _ in XCTFail("late camera error") })
            XCTAssertTrue(model.attachCamera(controller, generation: model.cameraGeneration))
            try await deliverTransfer(sealed, to: model, codeFirst: codeFirst)
            XCTAssertFalse(controller.permitsStart)
            let review = try XCTUnwrap(model.state?.review)
            XCTAssertTrue(try XCTUnwrap(review.routeReadiness.first).issues.contains(.hostTrustMissing))
            XCTAssertTrue(model.restoreConnectionIDs(review).isEmpty)
            model.commitReview(review, connectingTo: "m")
            XCTAssertFalse(model.busy)
            XCTAssertNil(model.workspaceDestination)
            model.setRestoreVisible(false)
            await model.restoreSettled()
        }
    }

    func testOneTapOpensOnlyTheReviewedAndSuccessfullyInstalledMachine() async throws {
        let sealed = try FTAG.seal(workspaceArchive(pinned: true), using: AppleCryptography())
        let model = await receivingModel()
        try await deliverTransfer(sealed, to: model, codeFirst: true)
        let review = try XCTUnwrap(model.state?.review)
        XCTAssertTrue(try XCTUnwrap(review.routeReadiness.first).isLocallyReady)
        XCTAssertEqual(model.restoreConnectionIDs(review), ["m"])
        XCTAssertNil(model.workspaceDestination)
        model.commitReview(review, connectingTo: "m")
        try await waitForAction(model)
        for _ in 0..<400 where model.workspaceDestination == nil { try await Task.sleep(for: .milliseconds(5)) }
        let saved = try XCTUnwrap(model.workspaces.first)
        let destination = try XCTUnwrap(model.workspaceDestination)
        XCTAssertEqual(destination.workspaceID, saved.id)
        XCTAssertEqual(destination.revision, saved.revision)
        XCTAssertEqual(destination.machineID, "m")
        XCTAssertEqual(destination.entry, .openTerminal)
        XCTAssertFalse(model.showRestore)
        XCTAssertFalse(model.requiresConnectionApproval(saved.id))
    }

    func testOfflineChoiceAndReimportDoNotInheritAConnectAction() async throws {
        let sealed = try FTAG.seal(workspaceArchive(pinned: true), using: AppleCryptography())
        let persistence = StoreTestPersistence()
        let model = await receivingModel(persistence: persistence)
        try await deliverTransfer(sealed, to: model, codeFirst: false)
        let review = try XCTUnwrap(model.state?.review)
        XCTAssertEqual(model.restoreConnectionIDs(review), ["m"])
        model.commitReview(review)
        try await waitForAction(model)
        let saved = try XCTUnwrap(model.state?.receipt?.workspace)
        XCTAssertTrue(model.requiresConnectionApproval(saved.id))
        XCTAssertNil(model.workspaceDestination)
        model.setRestoreVisible(false)
        await model.restoreSettled()

        let again = await receivingModel(persistence: persistence)
        try await deliverTransfer(sealed, to: again, codeFirst: true)
        let replacement = try XCTUnwrap(again.state?.review)
        XCTAssertTrue(again.restoreConnectionIDs(replacement).isEmpty)
        again.commitReview(review, connectingTo: "m")
        again.commitReview(replacement, connectingTo: "m")
        XCTAssertFalse(again.busy)
        XCTAssertEqual(again.state?.review?.token, replacement.token)
        XCTAssertNil(again.workspaceDestination)
        again.setRestoreVisible(false)
        await again.restoreSettled()
    }

    func testInterruptedOrFailedOneTapSaveCannotApproveConnections() async throws {
        let sealed = try FTAG.seal(workspaceArchive(pinned: true), using: AppleCryptography())
        for interrupt in [true, false] {
            let persistence = StoreTestPersistence()
            let model = await receivingModel(persistence: persistence)
            try await deliverTransfer(sealed, to: model, codeFirst: true)
            let review = try XCTUnwrap(model.state?.review)
            XCTAssertEqual(model.restoreConnectionIDs(review), ["m"])
            if !interrupt { persistence.configure(.before(.catalog)) }
            model.commitReview(review, connectingTo: "m")
            if interrupt { model.setScenePhase(.inactive) }
            try await waitForAction(model)
            await model.restoreSettled()
            XCTAssertNil(model.workspaceDestination)
            XCTAssertTrue(model.showRestore)
            if interrupt {
                XCTAssertNil(persistence.bytes(.catalog))
            } else {
                XCTAssertEqual(model.state?.phase, .recoveryRequired)
            }
            model.setRestoreVisible(false)
            await model.restoreSettled()
        }
    }

    private func workspaceWithPasswordFallback() throws -> [String: Any] {
        var root = try XCTUnwrap(JSONSerialization.jsonObject(with: workspaceArchive(pinned: true).workspace.raw) as? [String: Any])
        var workspace = try XCTUnwrap(root["workspace"] as? [String: Any])
        let fingerprint = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
        workspace["credentials"] = [["id": "missing", "algorithm": "ssh-ed25519", "public_fingerprint": fingerprint,
                                     "requirement": "matching_private_key", "private_material": "not_included"]]
        var routes = try XCTUnwrap(workspace["routes"] as? [[String: Any]])
        routes[0]["credential_refs"] = ["missing"]
        routes[0]["authentication_methods"] = ["publickey", "password"]
        workspace["routes"] = routes
        root["workspace"] = workspace
        return root
    }

    func testOneTapRechecksLocalRestrictionsAfterSaving() async throws {
        let crypto = AppleCryptography()
        let document = try WorkspaceDocument(data: JSONSerialization.data(withJSONObject: workspaceWithPasswordFallback()))
        let fingerprint = try XCTUnwrap(document.credentials.first?.fingerprint)
        let archive = try AirGapArchive(workspace: document, keys: [], using: crypto)
        let model = await receivingModel()
        try await deliverTransfer(FTAG.seal(archive, using: crypto), to: model, codeFirst: true)
        let review = try XCTUnwrap(model.state?.review)
        XCTAssertEqual(model.restoreConnectionIDs(review), ["m"])
        model.commitReview(review, connectingTo: "m")
        model.unconfirmedCredentialRevocations.insert(fingerprint)
        XCTAssertTrue(model.restoreConnectionIDs(review).isEmpty)
        try await waitForAction(model)
        let saved = try XCTUnwrap(model.state?.receipt?.workspace)
        XCTAssertTrue(model.showRestore)
        XCTAssertTrue(model.requiresConnectionApproval(saved.id))
        XCTAssertNil(model.workspaceDestination)
        model.setRestoreVisible(false)
        await model.restoreSettled()
    }

    private func recordingImage(_ qr: FixedQRCode) throws -> CGImage {
        let raster = try qr.raster(pixelSide: 1024)
        let provider = try XCTUnwrap(CGDataProvider(data: raster.pixels as CFData))
        return try XCTUnwrap(CGImage(width: raster.pixelSide, height: raster.pixelSide,
            bitsPerComponent: 8, bitsPerPixel: 8, bytesPerRow: raster.pixelSide,
            space: CGColorSpaceCreateDeviceGray(), bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.none.rawValue),
            provider: provider, decode: nil, shouldInterpolate: false, intent: .defaultIntent))
    }

    private func writeRecording(_ frames: [String], to url: URL) throws {
        let writer = try XCTUnwrap(CGImageDestinationCreateWithURL(url as CFURL, "public.png" as CFString, frames.count, nil))
        if frames.count > 1 {
            CGImageDestinationSetProperties(writer, [kCGImagePropertyPNGDictionary as String:
                [kCGImagePropertyAPNGLoopCount as String: 0]] as CFDictionary)
        }
        let options = [kCGImagePropertyPNGDictionary as String: [kCGImagePropertyAPNGDelayTime as String: 0.2]] as CFDictionary
        for text in frames {
            let qr = try text.hasPrefix("FTCODE1:") ? FixedQRCode(transferCodeFrame: text) : FixedQRCode(text: text)
            let image = try recordingImage(qr)
            CGImageDestinationAddImage(writer, image, options)
        }
        XCTAssertTrue(CGImageDestinationFinalize(writer))
    }

    private func readRecording(_ url: URL, on model: MobileWorkspaceModel) async throws {
        model.importFile(url)
        await model.restoreSettled()
        for _ in 0..<1500 where model.hasPendingImport || model.busy {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertFalse(model.busy)
        XCTAssertFalse(model.hasPendingImport)
        XCTAssertFalse(model.cameraRequested)
        XCTAssertNil(model.state?.receipt)
    }

    func testFilesReadsUnlockQRBeforeOrAfterDataAndKeepsMismatchedBackupsLocked() async throws {
        let crypto = AppleCryptography(), sealed = try sealedWorkspace()
        let sender = try OpticalSender(envelope: sealed.envelope, using: crypto)
        let code = sealed.code.reveal(using: crypto)
        let correct = TransferCodeFrame.text(envelopeDigest: sender.identity.envelopeDigest, code: code)
        let foreign = TransferCodeFrame.text(envelopeDigest: Data(repeating: 0xA5, count: 32), code: code)
        let incorrect = TransferCodeFrame.text(envelopeDigest: sender.identity.envelopeDigest,
                                              code: try sealedWorkspace().code.reveal(using: crypto))
        let data = try (1...sender.sourcePartCount(page: 0)).map { try sender.frame(page: 0, sequence: UInt32($0), using: crypto) }
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }
        for (name, frames, opens) in [("first", [correct] + data, true), ("last", data + [foreign, correct], true),
                                       ("foreign", [foreign] + data, false), ("missing", data, false),
                                       ("incorrect", [incorrect] + data, false)] {
            let file = directory.appendingPathComponent(name + ".apng")
            try writeRecording(frames, to: file)
            let persistence = StoreTestPersistence(), model = await receivingModel(persistence: persistence)
            try await readRecording(file, on: model)
            XCTAssertEqual(model.state?.phase, opens ? .review : .locked, name)
            XCTAssertEqual(model.state?.review?.document.name, opens ? "Camera handoff" : nil, name)
            XCTAssertNil(persistence.bytes(.catalog))
            XCTAssertNil(persistence.bytes(.journal))
            model.setRestoreVisible(false)
            await model.restoreSettled()
        }
    }

    func testEncryptedBackupOpensFromItsSavedQRImage() async throws {
        let crypto = AppleCryptography(), sealed = try sealedWorkspace()
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }
        let envelope = directory.appendingPathComponent("workspace.ftairgap")
        let qr = directory.appendingPathComponent("unlock.png")
        let unrelated = directory.appendingPathComponent("other.png")
        try sealed.envelope.write(to: envelope)
        try writeRecording([TransferCodeFrame.text(envelopeDigest: crypto.sha256(sealed.envelope),
            code: sealed.code.reveal(using: crypto))], to: qr)
        try writeRecording([TransferCodeFrame.text(envelopeDigest: Data(repeating: 0xA5, count: 32),
            code: sealed.code.reveal(using: crypto))], to: unrelated)
        let model = await receivingModel()
        try await readRecording(envelope, on: model)
        XCTAssertEqual(model.state?.phase, .locked)
        try await readRecording(unrelated, on: model)
        XCTAssertEqual(model.state?.phase, .locked)
        XCTAssertEqual(model.message, "No matching QR code found. Choose the transfer code QR for this backup.")
        try await readRecording(qr, on: model)
        XCTAssertNil(model.message)
        XCTAssertEqual(model.state?.review?.document.name, "Camera handoff")
        let first = try XCTUnwrap(model.state?.review?.token)
        model.setScenePhase(.inactive)
        await model.restoreSettled()
        model.setScenePhase(.active)
        await model.restoreSettled()
        XCTAssertEqual(model.state?.phase, .locked)
        XCTAssertNil(model.state?.review)
        try await readRecording(qr, on: model)
        let reopened = try XCTUnwrap(model.state?.review?.token)
        XCTAssertNotEqual(reopened, first)
        model.setRestoreVisible(false)
        await model.restoreSettled()
    }

    func testStartingOverCanUnlockTheSameRecordingAgain() async throws {
        let crypto = AppleCryptography(), sealed = try sealedWorkspace()
        let sender = try OpticalSender(envelope: sealed.envelope, using: crypto)
        let frames = try (1...sender.sourcePartCount(page: 0)).map {
            try sender.frame(page: 0, sequence: UInt32($0), using: crypto)
        }
        let code = TransferCodeFrame.text(envelopeDigest: sender.identity.envelopeDigest, code: sealed.code.reveal(using: crypto))
        let file = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString + ".apng")
        defer { try? FileManager.default.removeItem(at: file) }
        try writeRecording([code] + frames, to: file)
        let persistence = StoreTestPersistence(), model = await receivingModel(persistence: persistence)
        try await readRecording(file, on: model)
        let first = try XCTUnwrap(model.state?.review?.token)
        model.resetRestore()
        try await waitForAction(model)
        XCTAssertEqual(model.state?.phase, .idle)
        try await readRecording(file, on: model)
        let reopened = try XCTUnwrap(model.state?.review?.token)
        XCTAssertNotEqual(reopened, first)
        XCTAssertNil(persistence.bytes(.catalog))
        XCTAssertNil(persistence.bytes(.journal))
        model.setRestoreVisible(false)
        await model.restoreSettled()
    }

    func testStoppingRecordingDiscardsItsUnlockQR() async throws {
        let crypto = AppleCryptography(), sealed = try sealedWorkspace()
        let code = TransferCodeFrame.text(envelopeDigest: crypto.sha256(sealed.envelope), code: sealed.code.reveal(using: crypto))
        let other = TransferCodeFrame.text(envelopeDigest: Data(repeating: 0xA5, count: 32), code: sealed.code.reveal(using: crypto))
        let url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString + ".apng")
        defer { try? FileManager.default.removeItem(at: url) }
        try writeRecording(Array(repeating: [code, other], count: 8).flatMap { $0 }, to: url)
        let model = await receivingModel()
        model.importFile(url)
        for _ in 0..<800 where model.isReadingRecording && model.recordingProgress == nil {
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertNotNil(model.recordingProgress)
        XCTAssertTrue(model.isReadingRecording)
        model.stopReadingRecording()
        try await waitForAction(model)
        model.run { restore, state in try await restore.acceptEncryptedFile(sealed.envelope, generation: state.generation) }
        try await waitForAction(model)
        XCTAssertEqual(model.state?.phase, .locked)
        XCTAssertNil(model.state?.review)
        XCTAssertFalse(model.cameraRequested)
        model.setRestoreVisible(false)
        await model.restoreSettled()
    }

    private func workspaceWithBlockedMachine(secondReady: Bool = false) throws -> Data {
        var root = try workspaceWithPasswordFallback()
        var workspace = try XCTUnwrap(root["workspace"] as? [String: Any])
        let routes = try XCTUnwrap(workspace["routes"] as? [[String: Any]])
        var keyOnly = routes[0]
        keyOnly["id"] = "key-only"; keyOnly["authentication_methods"] = ["publickey"]
        workspace["routes"] = routes + [keyOnly]
        var machines = try XCTUnwrap(workspace["machines"] as? [[String: Any]])
        var blocked = machines[0]
        blocked["id"] = "blocked"; blocked["name"] = "Key only"
        blocked["route_refs"] = ["key-only"]; blocked["preferred_route_ref"] = "key-only"
        machines.append(blocked)
        var otherMachines = ["blocked"]
        if secondReady {
            var second = machines[0]
            second["id"] = "second"; second["name"] = "Other Mac"
            machines.append(second)
            otherMachines.append("second")
        }
        workspace["machines"] = machines
        var groups = try XCTUnwrap(workspace["groups"] as? [[String: Any]])
        groups.append(["id": "other", "name": "Other", "machine_order": otherMachines])
        workspace["groups"] = groups; root["workspace"] = workspace
        return try JSONSerialization.data(withJSONObject: root)
    }

    func testOneTapOpensTheChosenMachineAndRejectsMissingOrUnreadyTargets() async throws {
        let crypto = AppleCryptography()
        let document = try WorkspaceDocument(data: workspaceWithBlockedMachine(secondReady: true))
        let archive = try AirGapArchive(workspace: document, keys: [], using: crypto)
        let model = await receivingModel()
        try await deliverTransfer(FTAG.seal(archive, using: crypto), to: model, codeFirst: true)
        let review = try XCTUnwrap(model.state?.review)
        XCTAssertEqual(model.restoreConnectionIDs(review), ["m", "second"])
        for invalid in ["missing", "blocked"] {
            model.commitReview(review, connectingTo: invalid)
            XCTAssertFalse(model.busy)
            XCTAssertEqual(model.state?.review?.token, review.token)
            XCTAssertTrue(model.workspaces.isEmpty)
        }
        model.commitReview(review, connectingTo: "second")
        model.commitReview(review, connectingTo: "m")
        try await waitForAction(model)
        for _ in 0..<400 where model.workspaceDestination == nil { try await Task.sleep(for: .milliseconds(5)) }
        let saved = try XCTUnwrap(model.workspaces.first)
        let destination = try XCTUnwrap(model.workspaceDestination)
        XCTAssertEqual(destination.workspaceID, saved.id)
        XCTAssertEqual(destination.revision, saved.revision)
        XCTAssertEqual(destination.machineID, "second")
        XCTAssertEqual(destination.entry, .openTerminal)
        XCTAssertEqual(try saved.document().machines.count, 3)
        let ready = model.savedMachines(saved, document: document, forAutomaticLaunch: false)
        XCTAssertEqual(ready.map(\.id), ["m", "second"])
        XCTAssertTrue(model.savedMachines(saved, document: document, forAutomaticLaunch: true).isEmpty)
        XCTAssertEqual(ready.map { $0.connectionLabel(in: document) }, ["Mac", "Other Mac"])
    }

    func testSavedListIncludesUngroupedMachinesOnceAndDistinguishesIdenticalNames() async throws {
        let bytes = try workspaceWithBlockedMachine(secondReady: true)
        var root = try XCTUnwrap(JSONSerialization.jsonObject(with: bytes) as? [String: Any])
        var workspace = try XCTUnwrap(root["workspace"] as? [String: Any])
        var machines = try XCTUnwrap(workspace["machines"] as? [[String: Any]])
        var ungrouped = machines[0]
        ungrouped["id"] = "ungrouped"
        machines.append(ungrouped)
        var groups = try XCTUnwrap(workspace["groups"] as? [[String: Any]])
        groups[1]["machine_order"] = ["blocked", "second", "m"]
        workspace["groups"] = groups
        workspace["machines"] = machines
        root["workspace"] = workspace
        let data = try JSONSerialization.data(withJSONObject: root)
        let model = await receivingModel()
        model.run { restore, state in try await restore.acceptWorkspaceDocument(data, generation: state.generation) }
        try await waitForAction(model)
        let review = try XCTUnwrap(model.state?.review)
        model.commitReview(review)
        try await waitForAction(model)
        let saved = try XCTUnwrap(model.state?.receipt?.workspace)
        let document = try saved.document()
        let ready = model.savedMachines(saved, document: document, forAutomaticLaunch: false)
        XCTAssertEqual(ready.map(\.id), ["m", "second", "ungrouped"])
        XCTAssertEqual(ready.map { $0.connectionLabel(in: document) }, ["Mac (m)", "Other Mac", "Mac (ungrouped)"])
        XCTAssertTrue(model.requiresConnectionApproval(saved.id))
        XCTAssertTrue(model.savedMachines(saved, document: document, forAutomaticLaunch: true).isEmpty)
        XCTAssertNil(model.workspaceDestination)
        model.setRestoreVisible(false)
        await model.restoreSettled()
    }

    func testRestoreReceiptOpensBlockedMachineSettingsOfflineAndConnectsAPermittedAlternative() async throws {
        let bytes = try workspaceWithBlockedMachine()
        for connect in [false, true] {
            let model = await receivingModel()
            model.run { restore, state in try await restore.acceptWorkspaceDocument(bytes, generation: state.generation) }
            try await waitForAction(model)
            let review = try XCTUnwrap(model.state?.review)
            XCTAssertTrue(try XCTUnwrap(review.routeReadiness.first { $0.routeID == "r" }).isLocallyReady)
            XCTAssertFalse(try XCTUnwrap(review.routeReadiness.first { $0.routeID == "key-only" }).isLocallyReady)
            XCTAssertTrue(model.restoreConnectionIDs(review).isEmpty)
            model.commitReview(review, connectingTo: "m")
            XCTAssertFalse(model.busy)
            model.commitReview(review)
            try await waitForAction(model)
            let receipt = try XCTUnwrap(model.state?.receipt), saved = receipt.workspace
            XCTAssertEqual(receipt.missingCredentialIDs, ["missing"])
            let local = try XCTUnwrap(model.localPolicies[saved.id]), document = try saved.document()
            XCTAssertTrue(model.canOpenTerminal("m", in: local, document: document))
            XCTAssertFalse(model.canOpenTerminal("blocked", in: local, document: document))
            var stale = try XCTUnwrap(JSONSerialization.jsonObject(with: JSONEncoder().encode(saved)) as? [String: Any])
            stale["revision"] = UUID().uuidString
            let old = try JSONDecoder().decode(InstalledWorkspace.self, from: JSONSerialization.data(withJSONObject: stale))
            XCTAssertTrue(model.savedMachines(old, document: document, forAutomaticLaunch: false).isEmpty)
            model.openRestoredMachine("blocked", in: old, connect: false)
            model.openRestoredMachine("blocked", in: saved, connect: true)
            XCTAssertTrue(model.showRestore)
            XCTAssertNil(model.workspaceDestination)
            model.openRestoredMachine(connect ? "m" : "blocked", in: saved, connect: connect)
            await model.restoreSettled()
            for _ in 0..<400 where model.workspaceDestination == nil { try await Task.sleep(for: .milliseconds(5)) }
            let destination = try XCTUnwrap(model.workspaceDestination)
            XCTAssertEqual(destination.revision, saved.revision)
            XCTAssertEqual(destination.machineID, connect ? "m" : nil)
            XCTAssertEqual(destination.settingsMachineID, connect ? nil : "blocked")
            XCTAssertEqual(model.requiresConnectionApproval(saved.id), !connect)
        }
    }

    func testBlockedScanNeverStartsAfterStoppingLeavingOrChoosingAFile() async throws {
        for action in ["stop", "dismiss", "interrupt", "file"] {
            let network = WorkspaceNetworkActivity()
            var lease: WorkspaceNetworkLease? = try network.beginConnection()
            let store = WorkspaceStore(persistence: StoreTestPersistence(), vault: AppleWorkspaceVault())
            let restore = OfflineRestore(using: AppleCryptography(), store: store, networkActivity: network)
            let model = MobileWorkspaceModel(restore: restore, store: store,
                navigationDefaults: try XCTUnwrap(UserDefaults(suiteName: UUID().uuidString)))
            model.active = true
            model.requestCamera()
            await model.restoreSettled()
            XCTAssertTrue(model.offlineModeBlocked)
            XCTAssertTrue(model.requestingCameraAccess)
            XCTAssertFalse(model.cameraRequested)
            XCTAssertEqual(network.accounting().connections, 1)
            XCTAssertEqual(network.accounting().offlineRestores, 0)
            model.retryOfflineMode()
            await model.restoreSettled()
            XCTAssertTrue(model.offlineModeBlocked)
            XCTAssertFalse(model.cameraRequested)
            switch action {
            case "dismiss": model.setRestoreVisible(false)
            case "interrupt": model.setScenePhase(.inactive)
            case "file":
                let url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString + ".ftairgap")
                defer { try? FileManager.default.removeItem(at: url) }
                try sealedWorkspace().envelope.write(to: url)
                model.importFile(url)
                for _ in 0..<400 where !model.hasPendingImport {
                    try await Task.sleep(for: .milliseconds(5))
                }
                XCTAssertTrue(model.hasPendingImport)
                await model.restoreSettled()
                XCTAssertNotNil(lease)
                lease = nil
                model.retryOfflineMode()
                await model.restoreSettled()
                try await waitForAction(model)
                XCTAssertEqual(model.state?.phase, .locked)
            default: model.stopCamera()
            }
            XCTAssertFalse(model.requestingCameraAccess, action)
            lease = nil
            if !model.active { model.setScenePhase(.active) }
            else if !model.showRestore { model.setRestoreVisible(true) }
            else if model.offlineModeBlocked { model.retryOfflineMode() }
            await model.restoreSettled()
            XCTAssertFalse(model.offlineModeBlocked, action)
            XCTAssertFalse(model.cameraRequested, action)
            XCTAssertFalse(model.requestingCameraAccess, action)
            XCTAssertNil(model.message, action)
            XCTAssertEqual(network.accounting().offlineRestores, 1)
            model.setRestoreVisible(false)
            await model.restoreSettled()
            XCTAssertEqual(network.accounting().offlineRestores, 0)
        }
    }

    func testFirstCameraPermissionContinuesTheTapAcrossTheSystemAlert() async throws {
        for grantsBeforeActivation in [true, false] {
            let model = await receivingModel()
            model.cameraRequested = false
            let prompt = model.beginCameraPermission()
            model.setScenePhase(.inactive)
            if grantsBeforeActivation { model.finishCameraPermission(prompt, granted: true) }
            XCTAssertFalse(model.cameraRequested)
            model.setScenePhase(.active)
            await model.restoreSettled()
            if !grantsBeforeActivation { model.finishCameraPermission(prompt, granted: true) }
            XCTAssertTrue(model.cameraRequested, "Granting permission should complete the original Scan My Mac tap.")
            model.setRestoreVisible(false)
            await model.restoreSettled()
        }
    }

    func testLatePermissionAfterBackgroundOrClosingRestoreCannotReopenTheCamera() async {
        for closesRestore in [true, false] {
            let model = await receivingModel()
            model.cameraRequested = false
            let prompt = model.beginCameraPermission()
            if closesRestore { model.setRestoreVisible(false); model.setRestoreVisible(true) }
            else { model.setScenePhase(.background); model.setScenePhase(.active) }
            await model.restoreSettled()
            model.finishCameraPermission(prompt, granted: true)
            XCTAssertFalse(model.cameraRequested)
            model.setRestoreVisible(false)
            await model.restoreSettled()
        }
    }

    func testPhysicalCameraDeliversFreshVideoAfterScanAndAfterLeavingTheApp() async throws {
        guard let device = OpticalCamera.backCamera, AVCaptureDevice.authorizationStatus(for: .video) == .authorized,
              let scene = UIApplication.shared.connectedScenes.compactMap({ $0 as? UIWindowScene })
                .first(where: { $0.activationState == .foregroundActive }) else {
            throw XCTSkip("Requires a foreground physical iPhone with camera permission.")
        }
        let sealed = try sealedWorkspace()
        let baseline = try await rearCameraBrightness(device)
        for finishTransfer in [true, false] {
            let model = await receivingModel(), generation = model.cameraGeneration
            let controller = OpticalCamera.Coordinator(attach: { model.attachCamera($0, generation: generation) },
                onCode: { model.observed($0, cameraGeneration: generation) }, onError: { _ in XCTFail("camera failed") })
            let window = UIWindow(windowScene: scene)
            window.rootViewController = controller; window.isHidden = false
            defer { controller.retire(); window.isHidden = true; model.setRestoreVisible(false) }
            for _ in 0..<300 where !controller.capture.session.isRunning { try await Task.sleep(for: .milliseconds(20)) }
            guard controller.capture.session.isRunning else { return XCTFail("The live scanner never acquired the rear camera.") }
            if finishTransfer { try await deliverTransfer(sealed, to: model, codeFirst: false) }
            else { model.setScenePhase(.inactive) }
            await withCheckedContinuation { continuation in controller.capture.whenSettled { continuation.resume() } }
            XCTAssertFalse(controller.capture.session.isRunning)
            XCTAssertTrue(controller.capture.session.inputs.isEmpty && controller.capture.session.outputs.isEmpty)
            let brightness = try await rearCameraBrightness(device)
            let event = finishTransfer ? "transfer review" : "scene deactivation"
            let reading = "Rear camera brightness before scanning: \(baseline)/255, after \(event): \(brightness)/255."
            let evidence = XCTAttachment(string: reading)
            evidence.name = "Rear camera after \(event)"; evidence.lifetime = .keepAlways
            add(evidence)
            if baseline >= 40 { XCTAssertGreaterThan(brightness, 18, reading) }
        }
        try XCTSkipIf(baseline < 40, "Fresh frames arrived after both handoffs. A lit scene is required to verify picture content (baseline \(baseline)/255).")
    }

    private func rearCameraBrightness(_ device: AVCaptureDevice) async throws -> Int {
        let frames = expectation(description: "independent rear camera client received fresh frames")
        let probe = CameraHandoffProbe(received: frames)
        try await probe.start(device: device)
        await fulfillment(of: [frames], timeout: 8)
        let reading = await probe.stop()
        return try XCTUnwrap(reading)
    }
    func testFilesOpensMacRecordingProgressAndContinuesTheSameOfflineTransfer() async throws {
        let crypto = AppleCryptography(), persistence = StoreTestPersistence(), network = WorkspaceNetworkActivity()
        let restore = OfflineRestore(using: crypto,
            store: WorkspaceStore(persistence: persistence, vault: AppleWorkspaceVault()), networkActivity: network)
        let idle = await restore.status()
        let ready = try await restore.createRecipientRequest(generation: idle.generation)
        let envelope = try FTAG.sealArchiveBytes(Data(repeating: 7, count: 100),
            recipient: XCTUnwrap(ready.recipientRequest), transferID: Data(repeating: 2, count: 16),
            compress: false, using: crypto)
        let sender = try OpticalSender(envelope: envelope, using: crypto)
        var mac = OpticalRecordingRecovery()
        let recording = try mac.beginRecording()
        let first = try sender.frame(page: 0, sequence: 1, using: crypto)
        try mac.observe([first], recording: recording, using: crypto)
        mac.endRecording(recording)
        let bytes = try mac.decoderCheckpoint(using: crypto)
        let file = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
            .appendingPathExtension("ftqrprogress")
        defer { try? FileManager.default.removeItem(at: file) }

        let model = MobileWorkspaceModel(restore: restore)
        let priorBookmark = UserDefaults.standard.data(forKey: "live-screen")
        defer {
            model.setRestoreVisible(false); model.active = false
            if let priorBookmark { UserDefaults.standard.set(priorBookmark, forKey: "live-screen") }
        }
        model.active = true; model.state = ready
        func openSelectedFile() async throws {
            model.importFile(file)
            await model.restoreSettled()
            for _ in 0..<200 where model.busy || model.hasPendingImport {
                try await Task.sleep(for: .milliseconds(5))
            }
            XCTAssertFalse(model.busy); XCTAssertFalse(model.hasPendingImport)
        }

        // Damaged checkpoints cannot select a source or consume its recipient key.
        var damaged = bytes
        damaged[damaged.count - 1] ^= 1
        try damaged.write(to: file)
        try await openSelectedFile()
        XCTAssertNotNil(model.message)
        XCTAssertEqual(model.state?.phase, .idle); XCTAssertEqual(model.state?.recipientRequest, ready.recipientRequest)

        try bytes.write(to: file, options: .atomic)
        try await openSelectedFile()
        let partial = try XCTUnwrap(model.state)
        XCTAssertEqual(partial.phase, .collecting); XCTAssertEqual(partial.source, .optical)
        XCTAssertEqual(partial.identity, sender.identity); XCTAssertEqual(partial.receivedParts, 1)
        XCTAssertEqual(partial.recipientRequest, ready.recipientRequest)
        XCTAssertFalse(model.cameraRequested); XCTAssertFalse(model.isSavingScanProgress)
        XCTAssertNil(partial.review); XCTAssertNil(partial.receipt)

        model.importFile(file)
        XCTAssertFalse(model.hasPendingImport); XCTAssertEqual(model.state?.generation, partial.generation)
        model.importRestoreFiles([file, file])
        XCTAssertFalse(model.hasPendingImport); XCTAssertEqual(model.state?.generation, partial.generation)
        XCTAssertEqual(model.state?.receivedParts, partial.receivedParts)
        var current = partial
        for sequence in 2...(try sender.sourcePartCount(page: 0)) {
            let text = try sender.frame(page: 0, sequence: UInt32(sequence), using: crypto)
            current = try await restore.observeRecordingFrame([text], generation: current.generation)
        }
        XCTAssertEqual(current.phase, .locked); XCTAssertTrue(current.canUnlockRecipient)
        XCTAssertEqual(current.verifiedBytes, envelope.count); XCTAssertNil(current.review)
        XCTAssertThrowsError(try network.beginConnection())
        XCTAssertNil(persistence.bytes(.catalog)); XCTAssertNil(persistence.bytes(.journal))
    }

    func testFilesCombinesSelectedProgressBeforeAdmittingAnEncryptedTransfer() async throws {
        let crypto = AppleCryptography(), persistence = StoreTestPersistence(), network = WorkspaceNetworkActivity()
        let restore = OfflineRestore(using: crypto,
            store: WorkspaceStore(persistence: persistence, vault: AppleWorkspaceVault()), networkActivity: network)
        let idle = await restore.status()
        let ready = try await restore.createRecipientRequest(generation: idle.generation)
        let envelope = try FTAG.sealArchiveBytes(Data(repeating: 9, count: 100),
            recipient: XCTUnwrap(ready.recipientRequest), transferID: Data(repeating: 4, count: 16),
            compress: false, using: crypto)
        let sender = try OpticalSender(envelope: envelope, using: crypto)
        let count = try sender.sourcePartCount(page: 0)
        XCTAssertGreaterThan(count, 1)
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }
        let files = ["left.ftqrprogress", "right.ftqrprogress"].map { directory.appendingPathComponent($0) }
        for (offset, url) in files.enumerated() {
            var progress = OpticalRecordingRecovery()
            let recording = try progress.beginRecording()
            for sequence in stride(from: 1 + offset, through: count, by: 2) {
                let frame = try sender.frame(page: 0, sequence: UInt32(sequence), using: crypto)
                try progress.observe([frame], recording: recording, using: crypto)
            }
            progress.endRecording(recording)
            XCTAssertFalse(progress.progress.isComplete)
            try progress.decoderCheckpoint(using: crypto).write(to: url)
        }

        let model = MobileWorkspaceModel(restore: restore)
        let priorBookmark = UserDefaults.standard.data(forKey: "live-screen")
        defer {
            model.setRestoreVisible(false); model.active = false
            if let priorBookmark { UserDefaults.standard.set(priorBookmark, forKey: "live-screen") }
        }
        model.active = true; model.state = ready
        func open(_ selection: [URL]) async throws {
            model.importRestoreFiles(selection)
            await model.restoreSettled()
            for _ in 0..<200 where model.busy || model.hasPendingImport {
                try await Task.sleep(for: .milliseconds(5))
            }
            XCTAssertFalse(model.busy); XCTAssertFalse(model.hasPendingImport)
        }

        // Even after the first two files solve the transfer, the last selected
        // file must validate before any decoder is admitted to the phone.
        let damaged = directory.appendingPathComponent("damaged.ftqrprogress")
        try Data("invalid".utf8).write(to: damaged)
        try await open(files + [damaged])
        XCTAssertNotNil(model.message)
        XCTAssertEqual(model.state?.phase, .idle)
        XCTAssertEqual(model.state?.recipientRequest, ready.recipientRequest)
        XCTAssertNil(model.state?.identity)

        try await open(Array(files.reversed()))
        let locked = try XCTUnwrap(model.state)
        XCTAssertEqual(locked.source, .optical); XCTAssertEqual(locked.phase, .locked)
        XCTAssertEqual(locked.identity, sender.identity); XCTAssertEqual(locked.verifiedBytes, envelope.count)
        XCTAssertTrue(locked.canUnlockRecipient); XCTAssertNil(locked.review); XCTAssertNil(locked.receipt)
        XCTAssertFalse(model.cameraRequested); XCTAssertFalse(model.isSavingScanProgress)
        XCTAssertThrowsError(try network.beginConnection())
        XCTAssertNil(persistence.bytes(.catalog)); XCTAssertNil(persistence.bytes(.journal))

        model.importRestoreFiles(files)
        XCTAssertFalse(model.hasPendingImport); XCTAssertEqual(model.state?.generation, locked.generation)
        XCTAssertTrue(model.message?.contains("Start Over") == true)
    }

    private func partialScan() async throws
        -> (OfflineRestore<AppleCryptography>, OfflineRestoreStatus, StoreTestPersistence, WorkspaceNetworkActivity, OpticalSender) {
        let crypto = AppleCryptography(), persistence = StoreTestPersistence(), network = WorkspaceNetworkActivity()
        let restore = OfflineRestore(using: crypto,
            store: WorkspaceStore(persistence: persistence, vault: AppleWorkspaceVault()), networkActivity: network)
        var state = await restore.status()
        state = try await restore.createRecipientRequest(generation: state.generation)
        let archive = try workspaceArchive(paddingBytes: 40_000).encoded()
        let envelope = try FTAG.sealArchiveBytes(archive,
            recipient: XCTUnwrap(state.recipientRequest), transferID: Data(repeating: 2, count: 16),
            compress: false, using: crypto)
        let sender = try OpticalSender(envelope: envelope, using: crypto)
        state = try await restore.observe(sender.frame(page: 0, sequence: 1, using: crypto), generation: state.generation)
        state = try await restore.selectCandidate(generation: state.generation, digest: sender.identity.envelopeDigest)
        for sequence in 2...(try sender.sourcePartCount(page: 0)) {
            state = try await restore.observe(sender.frame(page: 0, sequence: UInt32(sequence), using: crypto),
                                              generation: state.generation)
        }
        state = try await restore.observe(sender.frame(page: 1, sequence: 1, using: crypto), generation: state.generation)
        XCTAssertEqual(state.verifiedPages, 1); XCTAssertEqual(state.independentParts, 1)
        return (restore, state, persistence, network, sender)
    }

    func testRecordingSelectionFinishesPartialScanAndStopsBeforeOpeningAnotherFile() async throws {
        let (restore, partial, persistence, network, sender) = try await partialScan()
        let crypto = AppleCryptography()
        let count = try sender.sourcePartCount(page: 1)
        XCTAssertGreaterThan(count, 3)
        var current = partial
        for number in 2..<(count - 1) {
            let text = try sender.frame(page: 1, sequence: UInt32(number), using: crypto)
            current = try await restore.observeRecordingFrame([text], generation: current.generation)
        }
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }
        var files: [URL] = []
        for number in (count - 1)...count {
            let text = try sender.frame(page: 1, sequence: UInt32(number), using: crypto)
            let image = try recordingImage(FixedQRCode(text: text))
            let file = directory.appendingPathComponent("piece-\(number).png")
            try XCTUnwrap(UIImage(cgImage: image).pngData()).write(to: file)
            files.append(file)
        }
        let model = MobileWorkspaceModel(restore: restore)
        let priorBookmark = UserDefaults.standard.data(forKey: "live-screen")
        defer {
            model.active = false; model.showRestore = false
            if let priorBookmark { UserDefaults.standard.set(priorBookmark, forKey: "live-screen") }
        }
        model.active = true; model.showRestore = true; model.state = current
        model.importRestoreFiles(files + [directory.appendingPathComponent("workspace.json")])
        XCTAssertFalse(model.hasPendingImport)
        XCTAssertTrue(model.message?.contains("individually") == true)
        XCTAssertEqual(model.state?.receivedParts, current.receivedParts)

        // The third recording deliberately does not exist. Completing the
        // transfer in the second recording must retire the remaining URLs.
        model.importRestoreFiles(files + [directory.appendingPathComponent("never-open.mp4")])
        await model.restoreSettled()
        for _ in 0..<1000 where model.busy || model.hasPendingImport {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertFalse(model.busy)
        XCTAssertFalse(model.hasPendingImport)
        XCTAssertEqual(model.state?.identity, sender.identity)
        XCTAssertEqual(model.state?.phase, .review)
        XCTAssertEqual(model.state?.verifiedBytes, sender.identity.envelopeLength)
        XCTAssertEqual(model.state?.review?.document.machines.map(\.name), ["Mac"])
        XCTAssertNil(model.message)
        XCTAssertNil(persistence.bytes(.catalog))
        XCTAssertNil(persistence.bytes(.journal))
        XCTAssertThrowsError(try network.beginConnection())
    }

    func testExportedPhoneScanFinishesInMacRecoveryWithoutChangingThePhoneScan() async throws {
        let (restore, partial, persistence, network, sender) = try await partialScan()
        let model = MobileWorkspaceModel(restore: restore)
        let priorBookmark = UserDefaults.standard.data(forKey: "live-screen")
        defer {
            model.active = false; model.showRestore = false
            if let priorBookmark { UserDefaults.standard.set(priorBookmark, forKey: "live-screen") }
        }
        model.active = true; model.showRestore = true; model.state = partial
        let bytes = try await model.portableScanProgress(generation: partial.generation)
        let crypto = AppleCryptography()
        var mac = OpticalRecordingRecovery()
        try mac.resumeCheckpoint(bytes, using: crypto)
        XCTAssertEqual(mac.progress.identity, partial.identity)
        XCTAssertEqual(mac.progress.verifiedPages, 1)
        XCTAssertEqual(mac.progress.receivedParts, partial.receivedParts)
        let recording = try mac.beginRecording()
        for sequence in 2...(try sender.sourcePartCount(page: 1)) {
            let text = try sender.frame(page: 1, sequence: UInt32(sequence), using: crypto)
            try mac.observe([text], recording: recording, using: crypto)
        }
        mac.endRecording(recording)
        let complete = try mac.envelope(using: crypto)
        XCTAssertEqual(crypto.sha256(complete), sender.identity.envelopeDigest)
        XCTAssertEqual(try FTAGHeader(envelope: complete).mode, .recipient)
        let current = await restore.status()
        XCTAssertEqual(current.phase, .collecting)
        XCTAssertEqual(current.receivedParts, partial.receivedParts)
        XCTAssertEqual(current.recipientRequest, partial.recipientRequest)
        XCTAssertFalse(model.isSavingScanProgress)
        XCTAssertThrowsError(try network.beginConnection())
        XCTAssertNil(persistence.bytes(.catalog)); XCTAssertNil(persistence.bytes(.journal))

        model.state = try await restore.resetIncompletePage(1, generation: current.generation)
        do {
            _ = try await model.portableScanProgress(generation: partial.generation)
            XCTFail("A previous scan generation must not export the repaired decoder.")
        } catch { XCTAssertEqual(error as? FTError, .stale) }
    }

    func testCameraFailureOffersRetryWithoutDiscardingCiphertextOrOfflineExclusion() async throws {
        let (restore, progress, persistence, network, _) = try await partialScan()
        let model = MobileWorkspaceModel(restore: restore)
        let priorBookmark = UserDefaults.standard.data(forKey: "live-screen")
        defer {
            model.cameraRequested = false; model.active = false; model.showRestore = false
            if let priorBookmark { UserDefaults.standard.set(priorBookmark, forKey: "live-screen") }
        }
        model.active = true; model.showRestore = true; model.state = progress
        model.cameraRequested = true
        let stoppedCamera = model.cameraGeneration
        model.cameraFailed(FTError.unsupported("camera.unavailable"), generation: stoppedCamera)

        XCTAssertFalse(model.cameraRequested, "The restore screen must expose Resume Camera again.")
        XCTAssertNotEqual(model.cameraGeneration, stoppedCamera)
        XCTAssertEqual(model.state?.identity, progress.identity)
        XCTAssertEqual(model.state?.generation, progress.generation)
        XCTAssertEqual(model.state?.verifiedBytes, progress.verifiedBytes)
        XCTAssertEqual(model.state?.independentParts, 1)
        XCTAssertNotNil(progress.recipientRequest)
        XCTAssertEqual(model.state?.recipientRequest, progress.recipientRequest)
        XCTAssertTrue(model.message?.contains("progress is kept") == true)
        XCTAssertEqual(network.accounting().offlineRestores, 1)
        XCTAssertThrowsError(try network.beginConnection())
        XCTAssertNil(persistence.bytes(.catalog)); XCTAssertNil(persistence.bytes(.journal))
        let retained = await restore.status()
        XCTAssertEqual(retained.identity, progress.identity)
        XCTAssertEqual(retained.receivedParts, progress.receivedParts)
        XCTAssertEqual(retained.recipientRequest, progress.recipientRequest)

        // A successful explicit retry requests a fresh scanner. An old
        // instance's delayed failure must not hide that replacement camera.
        model.cameraRequested = true
        let replacement = model.cameraGeneration
        model.message = nil
        model.cameraFailed(FTError.unsupported("camera.unavailable"), generation: stoppedCamera)
        XCTAssertTrue(model.cameraRequested); XCTAssertEqual(model.cameraGeneration, replacement)
        XCTAssertNil(model.message); XCTAssertEqual(model.state?.receivedParts, progress.receivedParts)
    }

    func testScanGuidanceRetiresWithTheCameraAndRestartsAfterPageRepair() async throws {
        let (restore, progress, persistence, network, _) = try await partialScan()
        var now = ContinuousClock.now
        let model = MobileWorkspaceModel(restore: restore, opticalScanNow: { now })
        let priorBookmark = UserDefaults.standard.data(forKey: "live-screen")
        defer {
            model.cameraRequested = false; model.active = false; model.showRestore = false
            if let priorBookmark { UserDefaults.standard.set(priorBookmark, forKey: "live-screen") }
        }
        model.active = true; model.showRestore = true; model.state = progress; model.cameraRequested = true
        let originalCamera = model.cameraGeneration
        now = now.advanced(by: .seconds(8)); model.state = progress
        XCTAssertEqual(model.opticalScanGuidance, .noRecentFrames)
        XCTAssertEqual(model.state?.receivedParts, progress.receivedParts)
        XCTAssertEqual(network.accounting().offlineRestores, 1)
        XCTAssertNil(persistence.bytes(.catalog)); XCTAssertNil(persistence.bytes(.journal))

        model.cameraRequested = false
        XCTAssertNil(model.opticalScanGuidance)
        now = now.advanced(by: .seconds(600))
        model.cameraRequested = true
        XCTAssertNotEqual(model.cameraGeneration, originalCamera)
        XCTAssertNil(model.opticalScanGuidance, "Paused time is not an active-camera stall.")
        model.cameraFailed(FTError.storage, generation: originalCamera)
        XCTAssertTrue(model.cameraRequested)
        now = now.advanced(by: .seconds(8)); model.state = progress
        XCTAssertEqual(model.opticalScanGuidance, .noRecentFrames)

        let repaired = try await restore.resetIncompletePage(1, generation: progress.generation)
        model.state = repaired
        XCTAssertNotEqual(repaired.generation, progress.generation)
        XCTAssertNil(model.opticalScanGuidance, "A deliberate repair gets a new monitoring generation.")
        XCTAssertEqual(repaired.verifiedBytes, progress.verifiedBytes)
        XCTAssertEqual(repaired.independentParts, 0)
        now = now.advanced(by: .seconds(8)); model.state = repaired
        XCTAssertEqual(model.opticalScanGuidance, .noRecentFrames)
        model.state = await restore.suspend()
        XCTAssertNil(model.opticalScanGuidance)
        model.active = false
        XCTAssertNil(model.opticalScanGuidance)
        XCTAssertEqual(network.accounting().offlineRestores, 1, "Advice and camera teardown do not release offline exclusion.")
    }

    func testRestartedCameraCannotConsumeThePreviousCamerasQueuedFrames() async throws {
        let (restore, progress, _, _, sender) = try await partialScan()
        let model = MobileWorkspaceModel(restore: restore)
        let priorBookmark = UserDefaults.standard.data(forKey: "live-screen")
        defer {
            model.setRestoreVisible(false); model.active = false
            if let priorBookmark { UserDefaults.standard.set(priorBookmark, forKey: "live-screen") }
        }
        model.active = true; model.showRestore = true; model.state = progress
        model.retryOfflineMode()
        await model.restoreSettled()
        model.cameraRequested = true
        let originalCamera = model.cameraGeneration, crypto = AppleCryptography()
        let obsolete = try sender.frame(page: 1, sequence: 2, using: crypto)
        let current = try sender.frame(page: 1, sequence: 3, using: crypto)
        let originalCheckpoint = try await restore.exportDecoderCheckpoint(generation: progress.generation)
        var expected = try OpticalReceiver(decoderCheckpoint: originalCheckpoint, using: crypto)
        try expected.receive(OpticalFrame(text: current), using: crypto)

        // No suspension occurs between queueing and replacement: the consumer
        // cannot admit this old frame before the camera generation is retired.
        model.observed(obsolete, cameraGeneration: originalCamera)
        model.cameraRequested = false; model.cameraRequested = true
        let replacementCamera = model.cameraGeneration
        model.observed(current, cameraGeneration: replacementCamera)
        let expectedParts = progress.receivedParts + 1
        for _ in 0..<200 {
            if (model.state?.receivedParts ?? 0) >= expectedParts { break }
            try await Task.sleep(for: .milliseconds(5))
        }
        let retained = await restore.status()
        XCTAssertEqual(model.state?.receivedParts, expectedParts)
        XCTAssertEqual(retained.receivedParts, expectedParts,
                       "Only the replacement camera's new independent piece may be admitted.")
        XCTAssertEqual(retained.verifiedBytes, progress.verifiedBytes)
        let checkpoint = try await restore.exportDecoderCheckpoint(generation: retained.generation)
        XCTAssertEqual(checkpoint, try expected.decoderCheckpoint(using: crypto),
                       "The retained equation must come from the replacement camera, not a delayed old symbol.")
        XCTAssertEqual(model.cameraGeneration, replacementCamera)
        model.setRestoreVisible(false)
        await model.restoreSettled()
    }

    func testConcurrentCameraStopsReleaseOutputsBeforeEverySettlement() async throws {
        let capture = OpticalCapture()
        let output = AVCaptureMetadataOutput()
        let session = capture.session
        XCTAssertFalse(session.isRunning)
        XCTAssertTrue(session.inputs.isEmpty)
        guard session.canAddOutput(output) else { return XCTFail("Cannot configure the input-free capture session") }
        session.addOutput(output)
        XCTAssertTrue(session.outputs.contains(output))

        await withTaskGroup(of: Bool.self) { group in
            for _ in 0..<8 {
                group.addTask {
                    capture.stop()
                    return await withCheckedContinuation { continuation in
                        capture.whenSettled {
                            continuation.resume(returning: capture.session.outputs.isEmpty && !capture.session.isRunning)
                        }
                    }
                }
            }
            for await released in group {
                XCTAssertTrue(released, "A second stop returned before the first had queued the release")
            }
        }
    }

    func testCameraCoordinatorDefersAndDeliversOnlyOneFailure() async {
        let delivered = expectation(description: "camera failure delivered outside the view update")
        var failures = 0
        let coordinator = OpticalCamera.Coordinator(onCode: { _ in XCTFail("unexpected camera observation") }, onError: { error in
            failures += 1
            XCTAssertEqual(error as? FTError, .unsupported("camera.unavailable"))
            delivered.fulfill()
        })
        XCTAssertTrue(coordinator.permitsStart)
        coordinator.failed(FTError.storage)
        coordinator.failed(FTError.storage)
        XCTAssertFalse(coordinator.permitsStart, "A failed scanner waits for an explicit replacement.")
        XCTAssertEqual(failures, 0, "UIViewRepresentable updates cannot synchronously mutate the model.")
        await fulfillment(of: [delivered], timeout: 2)
        XCTAssertEqual(failures, 1)
        coordinator.retire()
    }

    func testRetiredCameraCannotDeliverItsQueuedOrSubsequentFailure() async {
        let obsolete = expectation(description: "retired camera callback")
        obsolete.isInverted = true
        let coordinator = OpticalCamera.Coordinator(onCode: { _ in obsolete.fulfill() }, onError: { _ in obsolete.fulfill() })
        coordinator.failed(FTError.storage)
        coordinator.retire()
        coordinator.failed(FTError.storage)
        XCTAssertFalse(coordinator.permitsStart)
        await fulfillment(of: [obsolete], timeout: 0.1)
    }
}

/// Independent AVFoundation client, without a preview, QR decoder or file output.
private final class CameraHandoffProbe: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate, @unchecked Sendable {
    private let queue = DispatchQueue(label: "org.frankenterm.tests.camera-handoff")
    private let session = AVCaptureSession()
    private let received: XCTestExpectation
    private var firstFrame: CMTime?
    private var brightness: Int?
    private var delivered = false

    init(received: XCTestExpectation) { self.received = received }

    func start(device: AVCaptureDevice) async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            queue.async { [self] in
                do {
                    let input = try AVCaptureDeviceInput(device: device), output = AVCaptureVideoDataOutput()
                    session.beginConfiguration()
                    if session.canSetSessionPreset(.vga640x480) { session.sessionPreset = .vga640x480 }
                    guard session.canAddInput(input) else { session.commitConfiguration(); throw FTError.unsupported("input") }
                    session.addInput(input)
                    guard session.canAddOutput(output) else {
                        session.removeInput(input); session.commitConfiguration(); throw FTError.unsupported("output")
                    }
                    session.addOutput(output)
                    output.videoSettings = [kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA]
                    output.alwaysDiscardsLateVideoFrames = true
                    output.setSampleBufferDelegate(self, queue: queue)
                    session.commitConfiguration(); session.startRunning()
                    continuation.resume()
                } catch { continuation.resume(throwing: error) }
            }
        }
    }

    func captureOutput(_ output: AVCaptureOutput, didOutput sample: CMSampleBuffer, from connection: AVCaptureConnection) {
        guard !delivered, CMSampleBufferDataIsReady(sample), let image = CMSampleBufferGetImageBuffer(sample),
              CVPixelBufferGetWidth(image) > 0, CVPixelBufferGetHeight(image) > 0 else { return }
        let timestamp = CMSampleBufferGetPresentationTimeStamp(sample)
        guard let firstFrame else { self.firstFrame = timestamp; return }
        // Let automatic exposure settle before sampling. Keep only a brightness statistic.
        let elapsed = (timestamp - firstFrame).seconds
        guard elapsed >= 0.7,
              CVPixelBufferGetPixelFormatType(image) == kCVPixelFormatType_32BGRA,
              CVPixelBufferLockBaseAddress(image, .readOnly) == kCVReturnSuccess else { return }
        defer { CVPixelBufferUnlockBaseAddress(image, .readOnly) }
        guard let bytes = CVPixelBufferGetBaseAddress(image)?.assumingMemoryBound(to: UInt8.self) else { return }
        let width = CVPixelBufferGetWidth(image), height = CVPixelBufferGetHeight(image)
        let stride = CVPixelBufferGetBytesPerRow(image)
        var levels: [Int] = []
        for row in 0..<12 {
            let y = (2 * row + 1) * height / 24
            for column in 0..<16 {
                let x = (2 * column + 1) * width / 32
                let pixel = bytes + y * stride + x * 4
                levels.append((54 * Int(pixel[2]) + 183 * Int(pixel[1]) + 19 * Int(pixel[0])) / 256)
            }
        }
        levels.sort()
        brightness = max(brightness ?? 0, levels[levels.count * 9 / 10])
        if elapsed >= 1.3 { delivered = true; received.fulfill() }
    }

    func stop() async -> Int? {
        await withCheckedContinuation { continuation in
            queue.async { [self] in
                for case let output as AVCaptureVideoDataOutput in session.outputs { output.setSampleBufferDelegate(nil, queue: nil) }
                session.stopRunning()
                for output in session.outputs { session.removeOutput(output) }
                for input in session.inputs { session.removeInput(input) }
                continuation.resume(returning: brightness)
            }
        }
    }
}
