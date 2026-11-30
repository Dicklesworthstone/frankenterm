import Foundation
import XCTest
@testable import FrankenTermKit

@MainActor
final class OpticalRecordingRecoveryTests: XCTestCase {
    private let crypto = TestCryptography()

    private func envelope(size: Int = 100, marker: UInt8 = 41) throws -> Data {
        try FTAG.sealArchiveBytes(Data((0..<size).map { UInt8($0 % 251) }),
            code: TransferCode(secret: Data(repeating: 40, count: 16)),
            transferID: Data(repeating: marker, count: 16),
            salt: Data(repeating: 42, count: 16), nonce: Data(repeating: 43, count: 12),
            compress: false, using: crypto)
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

    func testPartialRecordingsRecoverExactCiphertextAndGenerateFreshTargetedRepair() async throws {
        let bytes = try envelope(size: 40_000)
        let sender = try OpticalSender(envelope: bytes, using: crypto)
        XCTAssertEqual(sender.identity.pageCount, 2)
        var recovery = OpticalRecordingRecovery()
        let first = try recovery.beginRecording()
        // The first recording contains a complete second page and only a few
        // independent parts of the first, with a repeated video hold frame.
        for sequence in 1...(try sender.sourcePartCount(page: 1)) {
            try recovery.observe([sender.frame(page: 1, sequence: UInt32(sequence), using: crypto)], recording: first, using: crypto)
        }
        for sequence in 1...7 {
            let text = try sender.frame(page: 0, sequence: UInt32(sequence), using: crypto)
            try recovery.observe([text, text], recording: first, using: crypto)
        }
        XCTAssertEqual(recovery.progress.verifiedPages, 1)
        XCTAssertEqual(recovery.progress.receivedParts, try sender.sourcePartCount(page: 1) + 7)
        recovery.endRecording(first)
        XCTAssertThrowsError(try recovery.envelope(using: crypto))
        let partial = recovery.progress
        let second = try recovery.beginRecording()
        XCTAssertEqual(recovery.progress, partial)
        for sequence in (8...(try sender.sourcePartCount(page: 0))).reversed() {
            try recovery.observe([sender.frame(page: 0, sequence: UInt32(sequence), using: crypto)], recording: second, using: crypto)
        }
        XCTAssertTrue(recovery.progress.isComplete)
        XCTAssertEqual(recovery.progress.verifiedBytes, bytes.count)
        XCTAssertEqual(recovery.progress.receivedParts, sender.identity.sourcePartCount)
        XCTAssertThrowsError(try recovery.envelope(using: crypto), "The native reader must relinquish its lease before publication.")
        recovery.endRecording(second)
        let recovered = try recovery.envelope(using: crypto)
        XCTAssertEqual(recovered, bytes)

        var replay = try OpticalExportSession(envelope: recovered, using: crypto)
        XCTAssertFalse(replay.hasTransferCode)
        XCTAssertThrowsError(try replay.revealTransferCode(using: crypto))
        var phone: OpticalReceiver?
        for page in [1, 0] {
            let playback = try replay.beginPlayback(symbolsPerSecond: 3, repairPage: page)
            let count = try sender.sourcePartCount(page: page)
            for index in 0...count {
                let frame = try OpticalFrame(text: replay.next(playback, using: crypto).text)
                XCTAssertEqual(frame.pageIndex, page)
                XCTAssertEqual(frame.identity, sender.identity)
                if phone == nil { phone = OpticalReceiver(selecting: frame) }
                try phone?.receive(frame, using: crypto)
                if index == count {
                    let components = frame.ur.split(separator: "/")
                    let part = try URPart(cbor: Bytewords.decode(components[2]))
                    XCTAssertGreaterThan(part.sequence, UInt32(count), "Reopened ciphertext must generate fresh repair beyond a finite recording.")
                }
            }
            replay.pause(playback)
        }
        XCTAssertEqual(try phone?.envelope(using: crypto), bytes)
        XCTAssertEqual(replay.envelope, bytes)
        XCTAssertEqual(try recovery.envelope(using: crypto), bytes)
    }

    func testRejectedEarlyFrameAllowsLaterFramesOfSameRecordingToComplete() async throws {
        let bytes = try envelope(), sender = try OpticalSender(envelope: bytes, using: crypto)
        var recovery = OpticalRecordingRecovery()
        let recording = try recovery.beginRecording()
        try recovery.observe([sender.frame(page: 0, sequence: 1, using: crypto)],
                             recording: recording, using: crypto)
        let before = recovery.progress
        let next = try sender.frame(page: 0, sequence: 2, using: crypto)
        for (index, conflict) in try pageMetadataConflicts(next).enumerated() {
            let progress = try recovery.observe([conflict], recording: recording, using: crypto)
            XCTAssertEqual(progress.rejectedSymbols, index + 1)
            XCTAssertEqual(progress.identity, before.identity)
            XCTAssertEqual(progress.receivedParts, before.receivedParts)
            XCTAssertEqual(progress.verifiedBytes, before.verifiedBytes)
        }
        // Rejections do not end the reader or allow another one to take over.
        XCTAssertThrowsError(try recovery.beginRecording()) {
            XCTAssertEqual($0 as? WorkspaceStoreError, .busy)
        }
        XCTAssertEqual(recovery.progress.rejectedSymbols, 2)
        for sequence in 2...(try sender.sourcePartCount(page: 0)) {
            try recovery.observe([sender.frame(page: 0, sequence: UInt32(sequence), using: crypto)],
                                 recording: recording, using: crypto)
        }
        XCTAssertTrue(recovery.progress.isComplete)
        XCTAssertEqual(recovery.progress.rejectedSymbols, 2)
        XCTAssertEqual(recovery.progress.receivedParts, sender.identity.sourcePartCount)
        XCTAssertThrowsError(try recovery.envelope(using: crypto)) {
            XCTAssertEqual($0 as? WorkspaceStoreError, .busy)
        }
        recovery.endRecording(recording)
        XCTAssertEqual(try recovery.envelope(using: crypto), bytes)
        let nextRecording = try recovery.beginRecording()
        XCTAssertEqual(recovery.progress.rejectedSymbols, 0)
        recovery.endRecording(recording)
        XCTAssertThrowsError(try recovery.observe([next], recording: recording, using: crypto)) {
            XCTAssertEqual($0 as? FTError, .stale)
        }
        XCTAssertThrowsError(try recovery.envelope(using: crypto)) {
            XCTAssertEqual($0 as? WorkspaceStoreError, .busy)
        }
        recovery.endRecording(nextRecording)
        XCTAssertEqual(try recovery.envelope(using: crypto), bytes)
    }

    func testUsefulSymbolAfterConflictsInSameImageCanCompleteRecovery() async throws {
        let bytes = try envelope(), sender = try OpticalSender(envelope: bytes, using: crypto)
        let count = try sender.sourcePartCount(page: 0)
        var recovery = OpticalRecordingRecovery()
        let recording = try recovery.beginRecording()
        for sequence in 1..<count {
            try recovery.observe([sender.frame(page: 0, sequence: UInt32(sequence), using: crypto)],
                                 recording: recording, using: crypto)
        }
        let final = try sender.frame(page: 0, sequence: UInt32(count), using: crypto)
        let complete = try recovery.observe(pageMetadataConflicts(final) + [final],
                                            recording: recording, using: crypto)
        XCTAssertTrue(complete.isComplete)
        XCTAssertEqual(complete.rejectedSymbols, 2)
        XCTAssertEqual(complete.receivedParts, sender.identity.sourcePartCount)
        XCTAssertEqual(complete.verifiedBytes, bytes.count)
        recovery.endRecording(recording)
        XCTAssertEqual(try recovery.envelope(using: crypto), bytes)
    }

    func testAdmittedContradictionStillStopsBeforeLaterSymbols() async throws {
        let sender = try OpticalSender(envelope: envelope(), using: crypto)
        let first = try sender.frame(page: 0, sequence: 1, using: crypto)
        guard case let .multipart(part) = try OpticalFrame(text: first).payload else {
            return XCTFail("expected multipart page")
        }
        var payload = part.payload; payload[0] ^= 1
        let contradictory = URPart(sequence: part.sequence, count: part.count, messageLength: part.messageLength,
                                   checksum: part.checksum, payload: payload)
        let poison = replacing(first, field: 6,
            with: "UR:BYTES/\(part.sequence)-\(part.count)/" + Bytewords.encode(contradictory.encoded()))
        var recovery = OpticalRecordingRecovery()
        let recording = try recovery.beginRecording()
        try recovery.observe([first], recording: recording, using: crypto)
        let next = try sender.frame(page: 0, sequence: 2, using: crypto)
        let conflict = try XCTUnwrap(pageMetadataConflicts(next).first)
        XCTAssertThrowsError(try recovery.observe([conflict, poison, next], recording: recording, using: crypto)) {
            XCTAssertEqual($0 as? FTError, .checksum)
        }
        XCTAssertEqual(recovery.progress.rejectedSymbols, 1)
        XCTAssertEqual(recovery.progress.receivedParts, 0)
        XCTAssertEqual(recovery.progress.verifiedBytes, 0)
        XCTAssertFalse(recovery.progress.isComplete)
        recovery.endRecording(recording)
        XCTAssertThrowsError(try recovery.envelope(using: crypto))
    }

    func testSavedPartialCheckpointResumesExactEquationsAcrossRecoveryInstances() async throws {
        let bytes = try envelope(size: 40_000)
        let sender = try OpticalSender(envelope: bytes, using: crypto)
        var original = OpticalRecordingRecovery()
        let first = try original.beginRecording()
        for sequence in 1...(try sender.sourcePartCount(page: 1)) {
            try original.observe([sender.frame(page: 1, sequence: UInt32(sequence), using: crypto)],
                                 recording: first, using: crypto)
        }
        for sequence in 2...7 {
            try original.observe([sender.frame(page: 0, sequence: UInt32(sequence), using: crypto)],
                                 recording: first, using: crypto)
        }
        let sourceCount = try sender.sourcePartCount(page: 0)
        var repair: String?
        for sequence in (sourceCount + 1)...(sourceCount + 4096) {
            let text = try sender.frame(page: 0, sequence: UInt32(sequence), using: crypto)
            guard case let .multipart(part) = try OpticalFrame(text: text).payload else { continue }
            let indexes = try URDegree(count: part.count).indexes(sequence: part.sequence, checksum: part.checksum, using: crypto)
            if indexes.contains(0), indexes.contains(where: { $0 >= 7 }) { repair = text; break }
        }
        // The missing first source part is present only in a mixed equation.
        // Without restoring that equation, later source parts cannot finish.
        try original.observe([XCTUnwrap(repair)], recording: first, using: crypto)
        XCTAssertFalse(original.progress.isComplete)
        original.endRecording(first)
        let saved = try original.decoderCheckpoint(using: crypto)
        XCTAssertTrue(saved.starts(with: Data("FTDC".utf8)))

        // The exact phone checkpoint codec reads the same independent equations.
        // No Mac-only wrapper, generated code or recipient secret is required.
        var phone = try OpticalReceiver(decoderCheckpoint: saved, using: crypto)
        XCTAssertEqual(try phone.decoderCheckpoint(using: crypto), saved)
        var restarted = OpticalRecordingRecovery()
        try restarted.resumeCheckpoint(saved, using: crypto)
        XCTAssertEqual(restarted.progress, original.progress)
        XCTAssertEqual(try restarted.decoderCheckpoint(using: crypto), saved)
        let next = try restarted.beginRecording()
        for sequence in (8...sourceCount).reversed() {
            let text = try sender.frame(page: 0, sequence: UInt32(sequence), using: crypto)
            try restarted.observe([text], recording: next, using: crypto)
            try phone.receive(OpticalFrame(text: text), using: crypto)
        }
        restarted.endRecording(next)
        XCTAssertEqual(try restarted.envelope(using: crypto), bytes)
        XCTAssertEqual(try phone.envelope(using: crypto), bytes)
        XCTAssertEqual(try original.decoderCheckpoint(using: crypto), saved,
                       "Saving and resuming cannot mutate the original recovery.")
    }

    func testCheckpointReplacementsNeverDiscardExistingEquations() async throws {
        let a = try OpticalSender(envelope: envelope(marker: 55), using: crypto)
        // A reused transfer ID still cannot stand in for the full identity.
        let b = try OpticalSender(envelope: envelope(size: 150, marker: 55), using: crypto)
        func partial(_ sender: OpticalSender, parts: Int) throws -> OpticalRecordingRecovery {
            var result = OpticalRecordingRecovery()
            let lease = try result.beginRecording()
            for sequence in 1...parts {
                try result.observe([sender.frame(page: 0, sequence: UInt32(sequence), using: crypto)],
                                   recording: lease, using: crypto)
            }
            result.endRecording(lease)
            return result
        }
        var current = try partial(a, parts: 3)
        let retained = try current.decoderCheckpoint(using: crypto)
        let older = try partial(a, parts: 1).decoderCheckpoint(using: crypto)
        let foreign = try partial(b, parts: 2).decoderCheckpoint(using: crypto)
        var corrupted = retained
        corrupted[corrupted.count - 1] ^= 1

        XCTAssertThrowsError(try current.resumeCheckpoint(corrupted, using: crypto)) {
            XCTAssertEqual($0 as? FTError, .checksum)
        }
        XCTAssertEqual(try current.decoderCheckpoint(using: crypto), retained)
        XCTAssertThrowsError(try current.resumeCheckpoint(foreign, using: crypto)) {
            XCTAssertEqual($0 as? OpticalRecordingRecoveryError, .differentTransfer)
        }
        XCTAssertEqual(try current.decoderCheckpoint(using: crypto), retained)
        XCTAssertThrowsError(try current.resumeCheckpoint(older, using: crypto)) {
            XCTAssertEqual($0 as? OpticalRecordingRecoveryError, .recoveryExists)
        }
        XCTAssertEqual(try current.decoderCheckpoint(using: crypto), retained)
        XCTAssertThrowsError(try current.resumeCheckpoint(
            Data(repeating: 0, count: OpticalReceiver.decoderCheckpointByteLimit + 1), using: crypto)) {
            XCTAssertEqual($0 as? FTError, .limit("scan.bytes"))
        }
        XCTAssertEqual(try current.decoderCheckpoint(using: crypto), retained)
        // Replacement is possible only after the user's explicit discard.
        current.discard()
        try current.resumeCheckpoint(foreign, using: crypto)
        XCTAssertEqual(current.progress.identity, b.identity)
        XCTAssertEqual(try current.decoderCheckpoint(using: crypto), foreign)
    }

    func testCheckpointSaveAndResumeRespectReaderOwnershipAndRetireOldCallbacks() async throws {
        let sender = try OpticalSender(envelope: envelope(), using: crypto)
        var recovery = OpticalRecordingRecovery()
        let original = try recovery.beginRecording()
        let first = try sender.frame(page: 0, sequence: 1, using: crypto)
        try recovery.observe([first], recording: original, using: crypto)
        XCTAssertThrowsError(try recovery.decoderCheckpoint(using: crypto)) {
            XCTAssertEqual($0 as? WorkspaceStoreError, .busy)
        }
        recovery.endRecording(original)
        let saved = try recovery.decoderCheckpoint(using: crypto)
        let held = try recovery.beginRecording()
        XCTAssertThrowsError(try recovery.resumeCheckpoint(saved, using: crypto)) {
            XCTAssertEqual($0 as? WorkspaceStoreError, .busy)
        }
        recovery.endRecording(held)
        XCTAssertEqual(try recovery.decoderCheckpoint(using: crypto), saved)
        recovery.discard()
        try recovery.resumeCheckpoint(saved, using: crypto)
        let second = try sender.frame(page: 0, sequence: 2, using: crypto)
        XCTAssertThrowsError(try recovery.observe([second], recording: original, using: crypto)) {
            XCTAssertEqual($0 as? FTError, .stale)
        }
        let active = try recovery.beginRecording()
        recovery.endRecording(held)
        try recovery.observe([second], recording: active, using: crypto)
        recovery.endRecording(active)
        var expected = try OpticalReceiver(decoderCheckpoint: saved, using: crypto)
        try expected.receive(OpticalFrame(text: second), using: crypto)
        XCTAssertEqual(try recovery.decoderCheckpoint(using: crypto), try expected.decoderCheckpoint(using: crypto))
    }

    func testEmptyAndCancelledCheckpointsNeverBecomeNewRecovery() async throws {
        let sender = try OpticalSender(envelope: envelope(), using: crypto)
        let frame = try OpticalFrame(text: sender.frame(page: 0, sequence: 1, using: crypto))
        let empty = try OpticalReceiver(selecting: frame).decoderCheckpoint(using: crypto)
        var recovery = OpticalRecordingRecovery()
        XCTAssertThrowsError(try recovery.decoderCheckpoint(using: crypto)) {
            XCTAssertEqual($0 as? OpticalRecordingRecoveryError, .noProgress)
        }
        XCTAssertThrowsError(try recovery.resumeCheckpoint(empty, using: crypto)) {
            XCTAssertEqual($0 as? OpticalRecordingRecoveryError, .noProgress)
        }
        XCTAssertNil(recovery.progress.identity)

        let lease = try recovery.beginRecording()
        try recovery.observe([sender.frame(page: 0, sequence: 1, using: crypto)], recording: lease, using: crypto)
        recovery.endRecording(lease)
        let saved = try recovery.decoderCheckpoint(using: crypto)
        let task = Task {
            var replacement = OpticalRecordingRecovery()
            withUnsafeCurrentTask { $0?.cancel() }
            do {
                try replacement.resumeCheckpoint(saved, using: TestCryptography())
                return (false, replacement)
            } catch { return (error is CancellationError, replacement) }
        }
        let result = await task.value
        XCTAssertTrue(result.0)
        XCTAssertNil(result.1.progress.identity)
        XCTAssertEqual(try recovery.decoderCheckpoint(using: crypto), saved)
    }

    func testCorruptInnerURFramesDoNotSelectASourceOrDiscardPartialRecording() async throws {
        func corruptChecksum(_ text: String) -> String {
            // Replace one valid Bytewords pair in the CRC, keeping the wrapper
            // and alphabet intact while guaranteeing an incorrect checksum.
            String(text.dropLast(2)) + (text.hasSuffix("AE") ? "AD" : "AE")
        }
        let bytes = try envelope(size: 40_000)
        let sender = try OpticalSender(envelope: bytes, using: crypto)
        let foreign = try OpticalSender(envelope: envelope(marker: 51), using: crypto)
        let corruptForeign = corruptChecksum(try foreign.frame(page: 0, sequence: 1, using: crypto))
        var recovery = OpticalRecordingRecovery()
        let recording = try recovery.beginRecording()
        try recovery.observe([corruptForeign], recording: recording, using: crypto)
        XCTAssertNil(recovery.progress.identity)
        XCTAssertEqual(recovery.progress.receivedParts, 0)
        for sequence in 1...(try sender.sourcePartCount(page: 1)) {
            try recovery.observe([
                corruptForeign, sender.frame(page: 1, sequence: UInt32(sequence), using: crypto)
            ], recording: recording, using: crypto)
        }
        for sequence in 1...7 {
            try recovery.observe([sender.frame(page: 0, sequence: UInt32(sequence), using: crypto)],
                                 recording: recording, using: crypto)
        }
        let before = recovery.progress
        XCTAssertEqual(before.identity, sender.identity)
        XCTAssertEqual(before.verifiedPages, 1)
        XCTAssertEqual(before.receivedParts, try sender.sourcePartCount(page: 1) + 7)
        let corrupt = corruptChecksum(try sender.frame(page: 0, sequence: 8, using: crypto))
        try recovery.observe([corrupt, corruptForeign], recording: recording, using: crypto)
        XCTAssertEqual(recovery.progress, before)
        for sequence in 8...(try sender.sourcePartCount(page: 0)) {
            try recovery.observe([sender.frame(page: 0, sequence: UInt32(sequence), using: crypto)],
                                 recording: recording, using: crypto)
        }
        XCTAssertTrue(recovery.progress.isComplete)
        recovery.endRecording(recording)
        XCTAssertEqual(try recovery.envelope(using: crypto), bytes)
    }

    func testSameFrameCompetingSourcesRejectBeforeSelectingEitherTransfer() async throws {
        let a = try OpticalSender(envelope: envelope(marker: 51), using: crypto)
        let b = try OpticalSender(envelope: envelope(marker: 52), using: crypto)
        var recovery = OpticalRecordingRecovery()
        let recording = try recovery.beginRecording()
        XCTAssertThrowsError(try recovery.observe([
            a.frame(page: 0, sequence: 1, using: crypto), b.frame(page: 0, sequence: 1, using: crypto)
        ], recording: recording, using: crypto)) {
            XCTAssertEqual($0 as? FTError, .malformed("recording.ambiguous_sources"))
        }
        XCTAssertNil(recovery.progress.identity)
        XCTAssertEqual(recovery.progress.receivedParts, 0)
        try recovery.observe([a.frame(page: 0, sequence: 1, using: crypto)], recording: recording, using: crypto)
        XCTAssertEqual(recovery.progress.identity, a.identity)
    }

    func testLaterForeignFramesNeverSwitchOrPartiallyEnterTheSelectedTransfer() async throws {
        let a = try OpticalSender(envelope: envelope(size: 100, marker: 53), using: crypto)
        // Reusing the same transfer ID does not weaken the full identity check.
        let b = try OpticalSender(envelope: envelope(size: 150, marker: 53), using: crypto)
        XCTAssertEqual(a.identity.transferID, b.identity.transferID)
        XCTAssertNotEqual(a.identity.envelopeDigest, b.identity.envelopeDigest)
        var recovery = OpticalRecordingRecovery()
        let first = try recovery.beginRecording()
        try recovery.observe([a.frame(page: 0, sequence: 1, using: crypto)], recording: first, using: crypto)
        recovery.endRecording(first)
        let second = try recovery.beginRecording()
        let before = recovery.progress
        let next = try a.frame(page: 0, sequence: 2, using: crypto)
        let conflict = try XCTUnwrap(pageMetadataConflicts(next).first)
        XCTAssertThrowsError(try recovery.observe([
            conflict, next, b.frame(page: 0, sequence: 1, using: crypto)
        ], recording: second, using: crypto)) {
            XCTAssertEqual($0 as? FTError, .malformed("recording.ambiguous_sources"))
        }
        XCTAssertEqual(recovery.progress, before)
        try recovery.observe([a.frame(page: 0, sequence: 2, using: crypto)], recording: second, using: crypto)
        XCTAssertEqual(recovery.progress.receivedParts, before.receivedParts + 1)
        XCTAssertEqual(recovery.progress.identity, a.identity)
    }

    func testUnrelatedCodesMalformedWrappersAndOversizedTextDoNotSelectOrUnlock() async throws {
        let sender = try OpticalSender(envelope: envelope(), using: crypto)
        let valid = try sender.frame(page: 0, sequence: 1, using: crypto)
        var recovery = OpticalRecordingRecovery()
        let recording = try recovery.beginRecording()
        let unrelated = ["", "https://example.invalid/transfer", "FTCODE1:0123456789ABCDEF:secret-code",
                         "FTRQ1:recipient-request", "FTQR1/not-a-frame", valid.lowercased(), String(repeating: "X", count: FTLimit.qrText + 1)]
        try recovery.observe(unrelated, recording: recording, using: crypto)
        XCTAssertNil(recovery.progress.identity)
        XCTAssertThrowsError(try recovery.observe(Array(repeating: valid, count: 9), recording: recording, using: crypto)) {
            XCTAssertEqual($0 as? FTError, .limit("recording.qr_count"))
        }
        XCTAssertNil(recovery.progress.identity)
        try recovery.observe(unrelated + [valid], recording: recording, using: crypto)
        XCTAssertEqual(recovery.progress.identity, sender.identity)
        XCTAssertEqual(recovery.progress.receivedParts, 1)
    }

    func testCancelledAndDiscardedReaderLeasesCannotContaminateResumedRecovery() async throws {
        let sender = try OpticalSender(envelope: envelope(), using: crypto)
        let other = try OpticalSender(envelope: envelope(marker: 54), using: crypto)
        var recovery = OpticalRecordingRecovery()
        let old = try recovery.beginRecording()
        try recovery.observe([sender.frame(page: 0, sequence: 1, using: crypto)], recording: old, using: crypto)
        recovery.endRecording(old)
        let next = try recovery.beginRecording()
        recovery.endRecording(old)
        XCTAssertThrowsError(try recovery.beginRecording())
        XCTAssertThrowsError(try recovery.observe([sender.frame(page: 0, sequence: 2, using: crypto)], recording: old, using: crypto)) {
            XCTAssertEqual($0 as? FTError, .stale)
        }
        try recovery.observe([sender.frame(page: 0, sequence: 2, using: crypto)], recording: next, using: crypto)
        XCTAssertEqual(recovery.progress.receivedParts, 2)
        recovery.discard()
        let replacement = try recovery.beginRecording()
        recovery.endRecording(next)
        XCTAssertThrowsError(try recovery.observe([sender.frame(page: 0, sequence: 3, using: crypto)], recording: next, using: crypto))
        try recovery.observe([other.frame(page: 0, sequence: 1, using: crypto)], recording: replacement, using: crypto)
        XCTAssertEqual(recovery.progress.identity, other.identity)
        XCTAssertEqual(recovery.progress.receivedParts, 1)
    }

    func testTaskCancellationBeforeAdmissionPreservesPartialRecovery() async throws {
        let sender = try OpticalSender(envelope: envelope(), using: crypto)
        var recovery = OpticalRecordingRecovery()
        let recording = try recovery.beginRecording()
        try recovery.observe([sender.frame(page: 0, sequence: 1, using: crypto)], recording: recording, using: crypto)
        let text = try sender.frame(page: 0, sequence: 2, using: crypto)
        let observations = try pageMetadataConflicts(text) + [text]
        let before = recovery.progress
        let task = Task { [recovery] in
            var candidate = recovery
            withUnsafeCurrentTask { $0?.cancel() }
            do {
                try candidate.observe(observations, recording: recording, using: TestCryptography())
                return (false, candidate)
            } catch {
                return (error is CancellationError, candidate)
            }
        }
        let result = await task.value
        XCTAssertTrue(result.0)
        XCTAssertEqual(result.1.progress, before)
        var resumed = result.1
        resumed.endRecording(recording)
        let next = try resumed.beginRecording()
        try resumed.observe(observations, recording: next, using: crypto)
        XCTAssertEqual(resumed.progress.receivedParts, before.receivedParts + 1)
        XCTAssertEqual(resumed.progress.rejectedSymbols, 2)
    }

    func testIncorrectPageDigestNeverPublishesAndGoodRecordingCanRepairPage() async throws {
        let bytes = try envelope()
        let sender = try OpticalSender(envelope: bytes, using: crypto)
        let count = try sender.sourcePartCount(page: 0)
        var recovery = OpticalRecordingRecovery()
        let first = try recovery.beginRecording()
        for sequence in 1...count {
            let text = replacing(try sender.frame(page: 0, sequence: UInt32(sequence), using: crypto),
                                 field: 5, with: String(repeating: "A", count: 64))
            if sequence == count {
                XCTAssertThrowsError(try recovery.observe([text], recording: first, using: crypto)) {
                    XCTAssertEqual($0 as? FTError, .checksum)
                }
            } else { try recovery.observe([text], recording: first, using: crypto) }
        }
        XCTAssertFalse(recovery.progress.isComplete)
        XCTAssertEqual(recovery.progress.verifiedBytes, 0)
        XCTAssertEqual(recovery.progress.receivedParts, 0)
        XCTAssertEqual(recovery.progress.rejectedSymbols, 0)
        recovery.endRecording(first)
        XCTAssertThrowsError(try recovery.envelope(using: crypto))
        let second = try recovery.beginRecording()
        for sequence in 1...count {
            try recovery.observe([sender.frame(page: 0, sequence: UInt32(sequence), using: crypto)], recording: second, using: crypto)
        }
        recovery.endRecording(second)
        XCTAssertEqual(try recovery.envelope(using: crypto), bytes)
    }

    func testUnadmittedMetadataCannotDiscardNearlyCompleteSavedRecovery() async throws {
        let bytes = try envelope(size: 40_000), sender = try OpticalSender(envelope: bytes, using: crypto)
        let count = try sender.sourcePartCount(page: 0)
        var original = OpticalRecordingRecovery()
        let recording = try original.beginRecording()
        for page in 0..<sender.identity.pageCount {
            let end = try sender.sourcePartCount(page: page) - (page == 0 ? 1 : 0)
            for sequence in 1...end {
                try original.observe([sender.frame(page: page, sequence: UInt32(sequence), using: crypto)],
                                     recording: recording, using: crypto)
            }
        }
        original.endRecording(recording)
        let saved = try original.decoderCheckpoint(using: crypto)
        let finalText = try sender.frame(page: 0, sequence: UInt32(count), using: crypto)
        for text in try pageMetadataConflicts(finalText) {
            var recovery = OpticalRecordingRecovery()
            try recovery.resumeCheckpoint(saved, using: crypto)
            let next = try recovery.beginRecording()
            let rejected = try recovery.observe([text], recording: next, using: crypto)
            XCTAssertEqual(rejected.rejectedSymbols, 1)
            XCTAssertEqual(rejected.receivedParts, original.progress.receivedParts)
            XCTAssertEqual(rejected.verifiedBytes, original.progress.verifiedBytes)
            // Inspect a value snapshot without ending the real reader. A
            // conflicting early frame leaves the saved equations byte-exact.
            var retained = recovery
            retained.endRecording(next)
            XCTAssertEqual(try retained.decoderCheckpoint(using: crypto), saved)
            try recovery.observe([finalText], recording: next, using: crypto)
            XCTAssertTrue(recovery.progress.isComplete)
            XCTAssertEqual(recovery.progress.rejectedSymbols, 1)
            recovery.endRecording(next)
            XCTAssertEqual(try recovery.envelope(using: crypto), bytes)
        }
    }

    func testExplicitRepairReopensPoisonedPageAndKeepsOtherSavedProgress() async throws {
        let bytes = try envelope(size: 70_000), sender = try OpticalSender(envelope: bytes, using: crypto)
        XCTAssertEqual(sender.identity.pageCount, 3)
        let firstText = try sender.frame(page: 0, sequence: 1, using: crypto)
        guard case let .multipart(part) = try OpticalFrame(text: firstText).payload else {
            return XCTFail("expected multipart page")
        }
        let competing = URPart(sequence: part.sequence, count: part.count, messageLength: part.messageLength,
                               checksum: part.checksum ^ 1, payload: part.payload)
        let poisoned = replacing(firstText, field: 6,
            with: "UR:BYTES/\(part.sequence)-\(part.count)/" + Bytewords.encode(competing.encoded()))
        var original = OpticalRecordingRecovery()
        let first = try original.beginRecording()
        try original.observe([poisoned], recording: first, using: crypto)
        for sequence in 1...(try sender.sourcePartCount(page: 1)) {
            try original.observe([sender.frame(page: 1, sequence: UInt32(sequence), using: crypto)],
                                 recording: first, using: crypto)
        }
        for sequence in 1...3 {
            try original.observe([sender.frame(page: 2, sequence: UInt32(sequence), using: crypto)],
                                 recording: first, using: crypto)
        }
        original.endRecording(first)
        var recovery = OpticalRecordingRecovery()
        try recovery.resumeCheckpoint(original.decoderCheckpoint(using: crypto), using: crypto)
        let next = try recovery.beginRecording()
        let rejected = try recovery.observe([firstText], recording: next, using: crypto)
        XCTAssertEqual(rejected.rejectedSymbols, 1)
        XCTAssertEqual(rejected.receivedParts, original.progress.receivedParts)
        recovery.endRecording(next)
        let repaired = try recovery.resetIncompletePage(0, identity: sender.identity)
        XCTAssertEqual(repaired.identity, sender.identity)
        XCTAssertEqual(repaired.verifiedPages, 1)
        XCTAssertEqual(repaired.verifiedBytes, FTLimit.page)
        XCTAssertEqual(repaired.receivedParts, try sender.sourcePartCount(page: 1) + 3)
        XCTAssertEqual(repaired.incompletePageIndices, [0, 2])
        let repairedCheckpoint = try recovery.decoderCheckpoint(using: crypto)
        var reopened = OpticalRecordingRecovery()
        try reopened.resumeCheckpoint(repairedCheckpoint, using: crypto)
        XCTAssertEqual(try reopened.decoderCheckpoint(using: crypto), repairedCheckpoint)
        XCTAssertEqual(reopened.progress.rejectedSymbols, 0)
        XCTAssertEqual(repaired.rejectedSymbols, 1)
        XCTAssertThrowsError(try recovery.observe([firstText], recording: next, using: crypto)) {
            XCTAssertEqual($0 as? FTError, .stale)
        }
        let last = try reopened.beginRecording()
        // Never retransmit the verified page or the other page's retained parts.
        for page in [0, 2] {
            let start = page == 0 ? 1 : 4
            for sequence in start...(try sender.sourcePartCount(page: page)) {
                try reopened.observe([sender.frame(page: page, sequence: UInt32(sequence), using: crypto)],
                                     recording: last, using: crypto)
            }
        }
        reopened.endRecording(last)
        XCTAssertTrue(reopened.progress.incompletePageIndices.isEmpty)
        XCTAssertEqual(try reopened.envelope(using: crypto), bytes)
    }

    func testPageRepairRejectsActiveReaderStaleSourceVerifiedPageAndCancellation() async throws {
        let sender = try OpticalSender(envelope: envelope(size: 40_000), using: crypto)
        var recovery = OpticalRecordingRecovery()
        let recording = try recovery.beginRecording()
        try recovery.observe([sender.frame(page: 0, sequence: 1, using: crypto)], recording: recording, using: crypto)
        for sequence in 1...(try sender.sourcePartCount(page: 1)) {
            try recovery.observe([sender.frame(page: 1, sequence: UInt32(sequence), using: crypto)],
                                 recording: recording, using: crypto)
        }
        let before = recovery.progress
        XCTAssertThrowsError(try recovery.resetIncompletePage(0, identity: sender.identity)) {
            XCTAssertEqual($0 as? WorkspaceStoreError, .busy)
        }
        XCTAssertEqual(recovery.progress, before)
        recovery.endRecording(recording)
        let checkpoint = try recovery.decoderCheckpoint(using: crypto)
        for page in [-1, 1, sender.identity.pageCount] {
            XCTAssertThrowsError(try recovery.resetIncompletePage(page, identity: sender.identity)) {
                XCTAssertEqual($0 as? FTError, .malformed("recording.incomplete_page"))
            }
            XCTAssertEqual(try recovery.decoderCheckpoint(using: crypto), checkpoint)
        }
        let other = try OpticalSender(envelope: envelope(size: 40_000, marker: 99), using: crypto)
        XCTAssertThrowsError(try recovery.resetIncompletePage(0, identity: other.identity)) {
            XCTAssertEqual($0 as? FTError, .stale)
        }
        XCTAssertEqual(try recovery.decoderCheckpoint(using: crypto), checkpoint)
        let cancelled = Task { [recovery] in
            var candidate = recovery
            withUnsafeCurrentTask { $0?.cancel() }
            do {
                try candidate.resetIncompletePage(0, identity: sender.identity)
                return (false, candidate.progress)
            } catch {
                return (error is CancellationError, candidate.progress)
            }
        }
        let result = await cancelled.value
        XCTAssertTrue(result.0)
        XCTAssertEqual(result.1, before)
    }

    func testWrongWholeDigestOrHeaderTransferIDCannotBecomeComplete() async throws {
        let sender = try OpticalSender(envelope: envelope(), using: crypto)
        let count = try sender.sourcePartCount(page: 0)
        for (field, length) in [(4, 64), (1, 32)] {
            var recovery = OpticalRecordingRecovery()
            let recording = try recovery.beginRecording()
            for sequence in 1...count {
                let text = replacing(try sender.frame(page: 0, sequence: UInt32(sequence), using: crypto),
                                     field: field, with: String(repeating: "C", count: length))
                if sequence == count {
                    XCTAssertThrowsError(try recovery.observe([text], recording: recording, using: crypto)) {
                        XCTAssertEqual($0 as? FTError, .checksum)
                    }
                } else { try recovery.observe([text], recording: recording, using: crypto) }
            }
            XCTAssertNil(recovery.progress.identity)
            XCTAssertFalse(recovery.progress.isComplete)
            XCTAssertEqual(recovery.progress.rejectedSymbols, 0)
            recovery.endRecording(recording)
            XCTAssertThrowsError(try recovery.envelope(using: crypto))
        }
    }

    func testRecipientBoundRecordingReopensWithoutReceivingARecipientSecret() async throws {
        let recipient = try RecipientSession(using: crypto)
        let bytes = try FTAG.sealArchiveBytes(Data("synthetic opaque recipient archive".utf8),
            recipient: recipient.request, transferID: Data(repeating: 71, count: 16), compress: false, using: crypto)
        let sender = try OpticalSender(envelope: bytes, using: crypto)
        var recovery = OpticalRecordingRecovery()
        let recording = try recovery.beginRecording()
        for page in 0..<sender.identity.pageCount {
            for sequence in 1...(try sender.sourcePartCount(page: page)) {
                try recovery.observe([sender.frame(page: page, sequence: UInt32(sequence), using: crypto)], recording: recording, using: crypto)
            }
        }
        recovery.endRecording(recording)
        let saved = try recovery.decoderCheckpoint(using: crypto)
        var restarted = OpticalRecordingRecovery()
        try restarted.resumeCheckpoint(saved, using: crypto)
        XCTAssertEqual(restarted.progress, recovery.progress)
        let recovered = try restarted.envelope(using: crypto)
        XCTAssertEqual(recovered, bytes)
        var replay = try OpticalExportSession(envelope: recovered, using: crypto)
        XCTAssertEqual(replay.mode, .recipient)
        XCTAssertFalse(replay.hasTransferCode)
        XCTAssertThrowsError(try replay.revealTransferCode(using: crypto))
        XCTAssertEqual(replay.identity, sender.identity)
    }
}
