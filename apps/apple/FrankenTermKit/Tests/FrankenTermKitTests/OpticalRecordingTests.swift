import Foundation
import XCTest
@testable import FrankenTermKit

@MainActor
final class OpticalRecordingTests: XCTestCase {
    private let crypto = TestCryptography()

    private func environment() -> (OfflineRestore<TestCryptography>, WorkspaceStore, StoreTestVault, WorkspaceNetworkActivity) {
        let vault = StoreTestVault(), network = WorkspaceNetworkActivity()
        let store = WorkspaceStore(persistence: StoreTestPersistence(), vault: vault)
        return (OfflineRestore(using: crypto, store: store, networkActivity: network), store, vault, network)
    }

    private func export() throws -> FTAG.Export {
        let (key, fingerprint) = try sampleKey(using: crypto)
        return try FTAG.seal(AirGapArchive(workspace: WorkspaceDocument(data: sampleManifest(fingerprint: fingerprint)),
                                           keys: [key], using: crypto), using: crypto)
    }

    private func envelope(transfer: UInt8 = 3) throws -> Data {
        let code = try TransferCode(secret: Data(repeating: 2, count: 16))
        return try FTAG.sealArchiveBytes(Data(repeating: 7, count: 40_000), code: code,
            transferID: Data(repeating: transfer, count: 16), salt: Data(repeating: 4, count: 16),
            nonce: Data(repeating: 5, count: 12), compress: false, using: crypto)
    }

    private func sender(transfer: UInt8 = 3) throws -> OpticalSender {
        try OpticalSender(envelope: envelope(transfer: transfer), using: crypto)
    }

    private func replacing(_ text: String, field: Int, with value: String) -> String {
        var fields = text.split(separator: "/", maxSplits: 6, omittingEmptySubsequences: false).map(String.init)
        fields[field] = value
        return fields.joined(separator: "/")
    }

    private func pageMetadataConflicts(_ text: String) throws -> [String] {
        let frame = try OpticalFrame(text: text)
        guard case let .multipart(part) = frame.payload else { throw FTError.malformed("test.multipart") }
        var digest = frame.pageDigest; digest[0] ^= 1
        let other = URPart(sequence: part.sequence, count: part.count, messageLength: part.messageLength,
                           checksum: part.checksum ^ 1, payload: part.payload)
        return [
            replacing(text, field: 5, with: digest.ftHex),
            replacing(text, field: 6,
                with: "UR:BYTES/\(part.sequence)-\(part.count)/" + Bytewords.encode(other.encoded()))
        ]
    }

    func testRecordingAdmitsOnlyBoundedLocalFormatsAndDecodedDimensions() async throws {
        for ext in ["mp4", "MP4", "mov", "m4v", "png", "apng"] {
            XCTAssertTrue(OpticalRecordingLimits.accepts(URL(fileURLWithPath: "/tmp/transfer.\(ext)")))
        }
        for path in ["https://example.invalid/transfer.mp4", "file:///tmp/transfer.json", "file:///tmp/transfer.gif"] {
            XCTAssertFalse(OpticalRecordingLimits.accepts(try XCTUnwrap(URL(string: path))))
        }
        try OpticalRecordingLimits.checkDimensions(width: 3840, height: 2160)
        for (width, height) in [(0, 1), (1, -1), (Int.max, 1), (4097, 1), (4096, 4096)] {
            XCTAssertThrowsError(try OpticalRecordingLimits.checkDimensions(width: width, height: height))
        }
    }

    private func pngCanvasHeader(width: UInt32, height: UInt32) -> Data {
        var header = Data([137, 80, 78, 71, 13, 10, 26, 10,
                           0, 0, 0, 13, 73, 72, 68, 82])
        for value in [width, height] {
            header.append(contentsOf: [UInt8(truncatingIfNeeded: value >> 24), UInt8(truncatingIfNeeded: value >> 16),
                                       UInt8(truncatingIfNeeded: value >> 8), UInt8(truncatingIfNeeded: value)])
        }
        return header
    }

    func testPNGCanvasPreflightAcceptsCanonicalBoundedHeaderWithoutImageMetadata() async throws {
        let dimensions: [(UInt32, UInt32)] = [(1, 1), (1024, 1024), (3840, 2160), (4096, 2048), (2048, 4096)]
        for (width, height) in dimensions {
            let header = pngCanvasHeader(width: width, height: height)
            XCTAssertEqual(header.count, 24)
            // No frame properties or image decoding are needed to bound the
            // full canvas; PNG and APNG share this exact header layout.
            try OpticalRecordingLimits.checkPNGCanvasHeader(header)
        }
    }

    func testPNGCanvasPreflightRejectsTruncationSignatureAndFirstChunkMismatch() async throws {
        let valid = pngCanvasHeader(width: 1024, height: 1024)
        for count in 0..<valid.count {
            XCTAssertThrowsError(try OpticalRecordingLimits.checkPNGCanvasHeader(Data(valid.prefix(count)))) { error in
                XCTAssertEqual(error as? FTError, .malformed("recording.png"))
            }
        }
        for offset in 0..<16 {
            var changed = valid
            changed[offset] ^= 1
            XCTAssertThrowsError(try OpticalRecordingLimits.checkPNGCanvasHeader(changed)) { error in
                XCTAssertEqual(error as? FTError, .malformed("recording.png"))
            }
        }
        // The helper consumes an exact fixed-size read, not arbitrary input.
        XCTAssertThrowsError(try OpticalRecordingLimits.checkPNGCanvasHeader(valid + Data([0])))
    }

    func testPNGCanvasPreflightRejectsZeroOversizedAndHugeUnsignedDimensions() async throws {
        let dimensions: [(UInt32, UInt32)] = [
            (0, 1), (1, 0), (4097, 1), (1, 4097), (4096, 2049), (4096, 4096),
            (0x80000000, 1), (1, 0x80000000), (.max, .max)
        ]
        for (width, height) in dimensions {
            XCTAssertThrowsError(try OpticalRecordingLimits.checkPNGCanvasHeader(pngCanvasHeader(width: width, height: height))) { error in
                XCTAssertEqual(error as? FTError, .limit("recording.dimensions"))
            }
        }
    }

    func testAmbiguousFirstImageDoesNotChooseEitherTransferOrAllocateProgress() async throws {
        let (restore, _, vault, _) = environment()
        let first = try sender(), other = try sender(transfer: 9)
        let before = await restore.status()
        do {
            _ = try await restore.observeRecordingFrame([
                first.frame(page: 0, sequence: 1, using: crypto),
                other.frame(page: 0, sequence: 1, using: crypto)
            ], generation: before.generation)
            XCTFail("ambiguous recording selected a source")
        } catch { XCTAssertEqual(error as? FTError, .malformed("recording.ambiguous_sources")) }
        let after = await restore.status()
        XCTAssertEqual(after.phase, .idle); XCTAssertNil(after.identity)
        XCTAssertEqual(after.generation, before.generation); XCTAssertEqual(after.receivedParts, 0)
        XCTAssertEqual(vault.creates, 0)
    }

    func testPartialRecordingCanContinueWithCameraAndForeignFramesCannotSwitchSources() async throws {
        let (restore, _, _, _) = environment(), source = try sender(), foreign = try sender(transfer: 8)
        var state = await restore.status()
        let first = try source.frame(page: 0, sequence: 1, using: crypto)
        state = try await restore.observeRecordingFrame([first, first], generation: state.generation)
        XCTAssertEqual(state.phase, .collecting); XCTAssertEqual(state.receivedParts, 1)
        let generation = state.generation
        state = try await restore.observeRecordingFrame([
            foreign.frame(page: 0, sequence: 1, using: crypto),
            source.frame(page: 0, sequence: 2, using: crypto)
        ], generation: generation)
        XCTAssertEqual(state.identity, source.identity); XCTAssertEqual(state.receivedParts, 2)
        XCTAssertEqual(state.verifiedPages, 0)
        // Ending a finite recording performs no finish/reset operation. The
        // ordinary camera can add the remaining pieces to this exact receiver.
        for page in 0..<source.identity.pageCount {
            for sequence in 1...(try source.sourcePartCount(page: page)) {
                state = try await restore.observe(source.frame(page: page, sequence: UInt32(sequence), using: crypto),
                                                  generation: generation)
            }
        }
        XCTAssertEqual(state.phase, .locked); XCTAssertEqual(state.identity, source.identity)
        XCTAssertEqual(state.generation, generation); XCTAssertEqual(state.verifiedPages, source.identity.pageCount)
        XCTAssertNil(state.receipt); XCTAssertNil(state.review)
    }

    func testCorruptRecordingFramesPreserveProgressAndCameraCanFinishExactCiphertext() async throws {
        func corruptChecksum(_ text: String) -> String {
            String(text.dropLast(2)) + (text.hasSuffix("AE") ? "AD" : "AE")
        }
        let (restore, store, vault, network) = environment(), exported = try export()
        let source = try OpticalSender(envelope: exported.envelope, using: crypto)
        let foreign = try sender(transfer: 8)
        let corruptForeign = corruptChecksum(try foreign.frame(page: 0, sequence: 1, using: crypto))
        try await restore.enterOfflineMode()
        var state = await restore.status()
        state = try await restore.observeRecordingFrame([corruptForeign], generation: state.generation)
        XCTAssertEqual(state.phase, .idle); XCTAssertNil(state.identity)
        state = try await restore.observeRecordingFrame([
            corruptForeign, source.frame(page: 0, sequence: 1, using: crypto)
        ], generation: state.generation)
        XCTAssertEqual(state.phase, .collecting); XCTAssertEqual(state.identity, source.identity)
        for sequence in 2...7 {
            state = try await restore.observeRecordingFrame([
                source.frame(page: 0, sequence: UInt32(sequence), using: crypto)
            ], generation: state.generation)
        }
        let before = state
        let corrupt = corruptChecksum(try source.frame(page: 0, sequence: 8, using: crypto))
        state = try await restore.observeRecordingFrame([corrupt, corruptForeign], generation: before.generation)
        XCTAssertEqual(state.generation, before.generation)
        XCTAssertEqual(state.phase, before.phase); XCTAssertEqual(state.identity, before.identity)
        XCTAssertEqual(state.receivedParts, before.receivedParts)
        XCTAssertEqual(state.verifiedPages, before.verifiedPages)
        XCTAssertEqual(state.verifiedBytes, before.verifiedBytes)
        for page in 0..<source.identity.pageCount {
            for sequence in 1...(try source.sourcePartCount(page: page)) {
                if page == 0 && sequence < 8 { continue }
                state = try await restore.observe(source.frame(page: page, sequence: UInt32(sequence), using: crypto),
                                                  generation: before.generation)
            }
        }
        XCTAssertEqual(state.phase, .locked); XCTAssertEqual(state.identity, source.identity)
        XCTAssertEqual(state.verifiedBytes, exported.envelope.count)
        XCTAssertNil(state.review); XCTAssertNil(state.receipt)
        let saved = try await restore.scanCheckpoint(generation: state.generation)
        let checkpoint = try XCTUnwrap(saved)
        let recovered = try OpticalReceiver(resuming: checkpoint, using: crypto)
        XCTAssertEqual(try recovered.envelope(using: crypto), exported.envelope)
        XCTAssertEqual(vault.creates, 0)
        let workspaces = try await store.load()
        XCTAssertTrue(workspaces.isEmpty)
        XCTAssertThrowsError(try network.beginConnection())
        XCTAssertEqual(network.accounting().connections, 0)
    }

    func testConflictingRecordingMetadataKeepsProgressAndLaterSymbolInImageCompletesExactEnvelope() async throws {
        let (restore, store, vault, network) = environment()
        let bytes = try envelope(), source = try OpticalSender(envelope: bytes, using: crypto)
        var state = await restore.status()
        // Retain one verified page and a nearly complete solver for the other.
        for sequence in 1...(try source.sourcePartCount(page: 1)) {
            state = try await restore.observeRecordingFrame([
                source.frame(page: 1, sequence: UInt32(sequence), using: crypto)
            ], generation: state.generation)
        }
        let count = try source.sourcePartCount(page: 0)
        for sequence in 1..<count {
            state = try await restore.observeRecordingFrame([
                source.frame(page: 0, sequence: UInt32(sequence), using: crypto)
            ], generation: state.generation)
        }
        let before = state
        let checkpoint = try await restore.exportDecoderCheckpoint(generation: state.generation)
        let final = try source.frame(page: 0, sequence: UInt32(count), using: crypto)
        let conflicts = try pageMetadataConflicts(final)
        XCTAssertEqual(before.verifiedPages, 1)
        XCTAssertEqual(before.independentParts, count - 1)
        for (index, conflict) in conflicts.enumerated() {
            state = try await restore.observeRecordingFrame([conflict], generation: state.generation)
            XCTAssertEqual(state.rejectedRecordingSymbols, index + 1)
            XCTAssertEqual(state.generation, before.generation)
            XCTAssertEqual(state.identity, before.identity)
            XCTAssertEqual(state.receivedParts, before.receivedParts)
            XCTAssertEqual(state.verifiedPages, before.verifiedPages)
            XCTAssertEqual(state.verifiedBytes, before.verifiedBytes)
            let retained = try await restore.exportDecoderCheckpoint(generation: state.generation)
            XCTAssertEqual(retained, checkpoint, "Rejected metadata must not mutate accepted equations or verified pages.")
        }
        state = try await restore.observeRecordingFrame(conflicts + [final], generation: state.generation)
        XCTAssertEqual(state.phase, .locked)
        XCTAssertEqual(state.rejectedRecordingSymbols, conflicts.count * 2)
        XCTAssertEqual(state.generation, before.generation)
        XCTAssertEqual(state.identity, source.identity)
        XCTAssertEqual(state.receivedParts, source.identity.sourcePartCount)
        XCTAssertEqual(state.verifiedPages, source.identity.pageCount)
        XCTAssertEqual(state.verifiedBytes, bytes.count)
        XCTAssertNil(state.review); XCTAssertNil(state.receipt)
        let saved = try await restore.scanCheckpoint(generation: state.generation)
        let recovered = try OpticalReceiver(resuming: XCTUnwrap(saved), using: crypto)
        XCTAssertEqual(try recovered.envelope(using: crypto), bytes)
        XCTAssertEqual(vault.creates, 0)
        let workspaces = try await store.load()
        XCTAssertTrue(workspaces.isEmpty)
        XCTAssertThrowsError(try network.beginConnection())
        XCTAssertEqual(network.accounting().connections, 0)
        state = try await restore.reset()
        XCTAssertEqual(state.rejectedRecordingSymbols, 0)
        XCTAssertNil(state.identity)
    }

    func testMatchingRecordingAdmitsFirstNewSymbolAfterPreviouslyOfferedCameraCandidate() async throws {
        let (restore, store, vault, network) = environment(), exported = try export()
        let source = try OpticalSender(envelope: exported.envelope, using: crypto)
        let foreign = try sender(transfer: 9)
        var state = await restore.status()
        state = try await restore.observe(source.frame(page: 0, sequence: 1, using: crypto), generation: state.generation)
        XCTAssertEqual(state.phase, .candidate)
        XCTAssertEqual(state.receivedParts, 0)
        let generation = state.generation
        state = try await restore.observeRecordingFrame([
            foreign.frame(page: 0, sequence: 1, using: crypto)
        ], generation: generation)
        XCTAssertEqual(state.phase, .candidate, "An unrelated recording cannot select the camera's candidate.")
        XCTAssertEqual(state.receivedParts, 0)
        state = try await restore.observeRecordingFrame([
            source.frame(page: 0, sequence: 2, using: crypto)
        ], generation: generation)
        XCTAssertEqual(state.phase, .collecting)
        XCTAssertEqual(state.receivedParts, 2, "Both the old camera candidate and first new recording symbol must be retained.")
        XCTAssertEqual(state.rejectedRecordingSymbols, 0)
        let count = try source.sourcePartCount(page: 0)
        XCTAssertGreaterThan(count, 2)
        for sequence in 3...count {
            state = try await restore.observeRecordingFrame([
                source.frame(page: 0, sequence: UInt32(sequence), using: crypto)
            ], generation: generation)
        }
        XCTAssertEqual(state.phase, .locked)
        XCTAssertEqual(state.generation, generation)
        let saved = try await restore.scanCheckpoint(generation: generation)
        let recovered = try OpticalReceiver(resuming: XCTUnwrap(saved), using: crypto)
        XCTAssertEqual(try recovered.envelope(using: crypto), exported.envelope)
        XCTAssertNil(state.review); XCTAssertNil(state.receipt)
        XCTAssertEqual(vault.creates, 0)
        let workspaces = try await store.load()
        XCTAssertTrue(workspaces.isEmpty)
        XCTAssertThrowsError(try network.beginConnection())
    }

    func testAdmittedRecordingContradictionStillStopsBeforeLaterUsefulSymbol() async throws {
        let (restore, store, vault, network) = environment(), source = try sender()
        var state = await restore.status()
        for sequence in 1...(try source.sourcePartCount(page: 1)) {
            state = try await restore.observeRecordingFrame([
                source.frame(page: 1, sequence: UInt32(sequence), using: crypto)
            ], generation: state.generation)
        }
        let first = try source.frame(page: 0, sequence: 1, using: crypto)
        state = try await restore.observeRecordingFrame([first], generation: state.generation)
        guard case let .multipart(part) = try OpticalFrame(text: first).payload else {
            return XCTFail("expected multipart page")
        }
        var payload = part.payload; payload[0] ^= 1
        let contradictory = URPart(sequence: part.sequence, count: part.count, messageLength: part.messageLength,
                                   checksum: part.checksum, payload: payload)
        let poison = replacing(first, field: 6,
            with: "UR:BYTES/\(part.sequence)-\(part.count)/" + Bytewords.encode(contradictory.encoded()))
        let next = try source.frame(page: 0, sequence: 2, using: crypto)
        let conflict = try XCTUnwrap(pageMetadataConflicts(next).first)
        let before = state
        do {
            _ = try await restore.observeRecordingFrame([conflict, poison, next], generation: state.generation)
            XCTFail("An admitted equation contradiction was treated as an ignorable observation.")
        } catch { XCTAssertEqual(error as? FTError, .checksum) }
        state = await restore.status()
        XCTAssertEqual(state.phase, .collecting)
        XCTAssertEqual(state.generation, before.generation)
        XCTAssertEqual(state.identity, before.identity)
        XCTAssertEqual(state.rejectedRecordingSymbols, 1)
        XCTAssertEqual(state.independentParts, 0, "The poisoned page must reset and the later symbol must remain unread.")
        XCTAssertEqual(state.verifiedPages, 1)
        XCTAssertEqual(state.verifiedBytes, before.verifiedBytes)
        XCTAssertNil(state.review); XCTAssertNil(state.receipt)
        XCTAssertEqual(vault.creates, 0)
        let workspaces = try await store.load()
        XCTAssertTrue(workspaces.isEmpty)
        XCTAssertThrowsError(try network.beginConnection())
    }

    func testRecordingEnvelopeDigestFailureStillRetiresSourceAndStopsBeforeAnotherSource() async throws {
        let (restore, store, vault, network) = environment(), exported = try export()
        let source = try OpticalSender(envelope: exported.envelope, using: crypto)
        var digest = source.identity.envelopeDigest; digest[0] ^= 1
        var state = await restore.status()
        let count = try source.sourcePartCount(page: 0)
        XCTAssertEqual(source.identity.pageCount, 1)
        XCTAssertGreaterThan(count, 1)
        for sequence in 1..<count {
            let text = try source.frame(page: 0, sequence: UInt32(sequence), using: crypto)
            state = try await restore.observeRecordingFrame([
                replacing(text, field: 4, with: digest.ftHex)
            ], generation: state.generation)
        }
        let generation = state.generation
        let final = try source.frame(page: 0, sequence: UInt32(count), using: crypto)
        do {
            _ = try await restore.observeRecordingFrame([
                replacing(final, field: 4, with: digest.ftHex),
                source.frame(page: 0, sequence: 1, using: crypto)
            ], generation: generation)
            XCTFail("A completed envelope with a mismatched digest was accepted or skipped.")
        } catch { XCTAssertEqual(error as? FTError, .checksum) }
        state = await restore.status()
        XCTAssertEqual(state.phase, .idle); XCTAssertNil(state.identity)
        XCTAssertNotEqual(state.generation, generation)
        XCTAssertEqual(state.receivedParts, 0); XCTAssertEqual(state.verifiedBytes, 0)
        XCTAssertEqual(state.rejectedRecordingSymbols, 0)
        XCTAssertNil(state.review); XCTAssertNil(state.receipt)
        XCTAssertEqual(vault.creates, 0)
        let workspaces = try await store.load()
        XCTAssertTrue(workspaces.isEmpty)
        XCTAssertThrowsError(try network.beginConnection())
    }

    func testRecordingNeverConsumesCodeOrInstallsEvenAfterCiphertextCompletionAndUnlock() async throws {
        let (restore, store, vault, network) = environment(), exported = try export()
        let source = try OpticalSender(envelope: exported.envelope, using: crypto)
        try await restore.enterOfflineMode()
        var state = await restore.status()
        let code = exported.code.reveal(using: crypto)
        let codeFrame = "FTCODE1:\(TransferCodeFrame.digestPrefix(source.identity.envelopeDigest)):\(code)"
        state = try await restore.observeRecordingFrame([codeFrame, "https://example.invalid", "FTQR1/invalid"], generation: state.generation)
        XCTAssertEqual(state.phase, .idle)
        for page in 0..<source.identity.pageCount {
            for sequence in 1...(try source.sourcePartCount(page: page)) {
                state = try await restore.observeRecordingFrame([
                    codeFrame, source.frame(page: page, sequence: UInt32(sequence), using: crypto)
                ], generation: state.generation)
            }
        }
        XCTAssertEqual(state.phase, .locked); XCTAssertNil(state.review); XCTAssertNil(state.receipt)
        XCTAssertEqual(vault.creates, 0)
        let beforeUnlock = try await store.load()
        XCTAssertTrue(beforeUnlock.isEmpty)
        XCTAssertThrowsError(try network.beginConnection())
        XCTAssertEqual(network.accounting().connections, 0)
        state = try await restore.unlock(enteredCode: code, generation: state.generation)
        XCTAssertEqual(state.phase, .review); XCTAssertNotNil(state.review); XCTAssertNil(state.receipt)
        XCTAssertEqual(vault.creates, 0)
        let beforeApproval = try await store.load()
        XCTAssertTrue(beforeApproval.isEmpty)
        XCTAssertEqual(network.accounting().offlineRestores, 1)
        XCTAssertThrowsError(try network.beginConnection())
    }

    func testSuspensionAndResetRetireRecordingCallbacksWithoutLosingVerifiedPieces() async throws {
        let (restore, _, _, _) = environment(), source = try sender()
        var state = await restore.status()
        for sequence in 1...(try source.sourcePartCount(page: 0)) {
            state = try await restore.observeRecordingFrame([source.frame(page: 0, sequence: UInt32(sequence), using: crypto)],
                                                            generation: state.generation)
        }
        XCTAssertEqual(state.verifiedPages, 1)
        let old = state.generation, next = try source.frame(page: 1, sequence: 1, using: crypto)
        _ = await restore.suspend()
        do {
            _ = try await restore.observeRecordingFrame([next], generation: old)
            XCTFail("suspended recording callback was accepted")
        } catch { XCTAssertEqual(error as? FTError, .stale) }
        state = await restore.resume()
        XCTAssertEqual(state.verifiedPages, 1); XCTAssertNotEqual(state.generation, old)
        state = try await restore.observeRecordingFrame([next], generation: state.generation)
        XCTAssertEqual(state.independentParts, 1)
        let retired = state.generation
        state = try await restore.reset()
        do {
            _ = try await restore.observeRecordingFrame([next], generation: retired)
            XCTFail("old recording selected a source after reset")
        } catch { XCTAssertEqual(error as? FTError, .stale) }
        let after = await restore.status()
        XCTAssertEqual(after.phase, .idle); XCTAssertNil(after.identity)
        XCTAssertEqual(after.generation, state.generation)
    }

    func testCancelledOrOversizedFrameAdmissionCannotMutateReceiver() async throws {
        let (restore, _, _, _) = environment(), source = try sender()
        let state = await restore.status(), text = try source.frame(page: 0, sequence: 1, using: crypto)
        do {
            _ = try await restore.observeRecordingFrame(Array(repeating: text, count: OpticalRecordingLimits.maximumCodesPerFrame + 1),
                                                        generation: state.generation)
            XCTFail("accepted too many codes from one image")
        } catch { XCTAssertEqual(error as? FTError, .limit("recording.qr_count")) }
        let cancelled = Task {
            withUnsafeCurrentTask { $0?.cancel() }
            return try await restore.observeRecordingFrame([text], generation: state.generation)
        }
        do { _ = try await cancelled.value; XCTFail("cancelled reader mutated restore") }
        catch { XCTAssertTrue(error is CancellationError) }
        let after = await restore.status()
        XCTAssertEqual(after.phase, .idle); XCTAssertNil(after.identity); XCTAssertEqual(after.receivedParts, 0)
    }

    #if canImport(AVFoundation) && canImport(ImageIO) && canImport(Vision) && canImport(CryptoKit) && canImport(Darwin)
    func testNativeMP4AndAPNGRoundTripPinsTheSelectedRecordingAcrossCallbacks() async throws {
        try skipIfSimulatorLacksVisionBarcodeInference()
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent("ft-recording-" + UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }
        let exported = try export()
        for ext in ["apng", "mp4"] {
            let url = directory.appendingPathComponent("transfer.\(ext)")
            if ext == "apng" {
                _ = try await NativeOpticalPresentation().saveAnimation(envelope: exported.envelope, to: url)
            } else {
                _ = try await NativeOpticalVideo().save(source: OpticalVideoSource(envelope: exported.envelope), to: url)
            }
            let (restore, store, vault, _) = environment()
            try await restore.enterOfflineMode()
            let generation = await restore.status().generation
            let read = try await NativeOpticalRecording().read(url) { texts, progress in
                if progress.framesRead == 1 {
                    // File providers can replace a selection during an awaited
                    // callback. The decoder must finish from its admitted copy,
                    // including subsequent metadata checks and lazy reads.
                    try Data().write(to: url, options: .atomic)
                }
                let status = try await restore.observeRecordingFrame(texts, generation: generation)
                return status.phase != .locked
            }
            let status = await restore.status()
            XCTAssertGreaterThan(read.framesRead, 0); XCTAssertFalse(read.reachedEnd)
            XCTAssertEqual(status.phase, .locked)
            XCTAssertEqual(status.identity?.envelopeDigest, crypto.sha256(exported.envelope))
            let savedScan = try await restore.scanCheckpoint(generation: status.generation)
            let checkpoint = try XCTUnwrap(savedScan)
            let recovered = try OpticalReceiver(resuming: checkpoint, using: crypto)
            XCTAssertEqual(try recovered.envelope(using: crypto), exported.envelope)
            XCTAssertEqual(try Data(contentsOf: url), Data(), "the provider's replacement is never overwritten or removed")
            XCTAssertEqual(vault.creates, 0)
            let saved = try await store.load(); XCTAssertTrue(saved.isEmpty)
        }
    }
    #endif
}
