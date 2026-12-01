import XCTest
import UIKit
import Vision
@testable import FrankenTermKit
@testable import FrankenTerm

/// App-owned scanner lifecycle, without camera permissions or a live camera.
/// Physical QR capture remains part of device qualification.
@MainActor
final class MobileOpticalRestoreTests: XCTestCase {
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
        // The receiver treats these synthetic encrypted bytes as opaque. This
        // test never decrypts an archive or touches Keychain/publication.
        let envelope = try FTAG.sealArchiveBytes(Data(repeating: 7, count: 40_000),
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
        let (restore, partial, _, network, sender) = try await partialScan()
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
            let raster = try FixedQRCode(text: text).raster(pixelSide: 1024)
            let provider = try XCTUnwrap(CGDataProvider(data: raster.pixels as CFData))
            let image = try XCTUnwrap(CGImage(width: raster.pixelSide, height: raster.pixelSide,
                bitsPerComponent: 8, bitsPerPixel: 8, bytesPerRow: raster.pixelSide,
                space: CGColorSpaceCreateDeviceGray(), bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.none.rawValue),
                provider: provider, decode: nil, shouldInterpolate: false, intent: .defaultIntent))
            #if targetEnvironment(simulator)
            if files.isEmpty {
                do { try VNImageRequestHandler(cgImage: image, options: [:]).perform([VNDetectBarcodesRequest()]) }
                catch let error as NSError where error.domain == VNErrorDomain && error.code == VNErrorCode.internalError.rawValue {
                    throw XCTSkip("This simulator cannot run Vision barcode inference. Run the recording intake test on a device.")
                }
            }
            #endif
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
        XCTAssertEqual(model.state?.phase, .locked)
        XCTAssertEqual(model.state?.verifiedBytes, sender.identity.envelopeLength)
        XCTAssertTrue(model.message?.contains("Encrypted transfer recovered") == true)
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
