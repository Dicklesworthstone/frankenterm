#if canImport(AVFoundation) && canImport(CoreImage) && canImport(Vision) && canImport(CryptoKit) && canImport(Darwin)
import Foundation
import XCTest
@preconcurrency import AVFoundation
import CoreImage
import CoreMedia
import CoreVideo
import Vision
@testable import FrankenTermKit

/// These tests require an Apple SDK and actual native H.264/Vision execution.
/// A passing Linux suite does not run or qualify this movie pipeline.
@MainActor
final class AppleOpticalVideoTests: XCTestCase {
    private let crypto = AppleCryptography()

    private func directory() throws -> URL {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent("ft-video-test-" + UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false)
        return root
    }

    private func source(bytes: Int) throws -> OpticalVideoSource {
        try OpticalVideoSource(envelope: FTAG.sealArchiveBytes(Data(repeating: 7, count: bytes),
            code: TransferCode(secret: Data(repeating: 1, count: 16)), transferID: Data(repeating: 2, count: 16),
            salt: Data(repeating: 3, count: 16), nonce: Data(repeating: 4, count: 12), compress: false, using: crypto))
    }

    /// Independently reread the published file, converting decoded pixels to
    /// CGImage before Vision. Production verifies CVPixelBuffer directly.
    private func decodePublishedMovie(_ url: URL, source: OpticalVideoSource, rate: Int,
                                      repairPage: Int? = nil, repairRequest: OpticalRepairRequest? = nil,
                                      continuing initial: OpticalReceiver? = nil) async throws -> OpticalReceiver {
        let sender = try OpticalSender(envelope: source.envelope, using: crypto)
        let plan = try OpticalVideoPlan(sender: sender, symbolsPerSecond: rate,
                                        repairPage: repairPage, repairRequest: repairRequest)
        let asset = AVURLAsset(url: url)
        let tracks = try await asset.load(.tracks)
        let duration = try await asset.load(.duration)
        let metadata = try await asset.load(.metadata)
        XCTAssertEqual(tracks.count, 1)
        let track = try XCTUnwrap(tracks.first)
        XCTAssertEqual(track.mediaType, .video)
        XCTAssertTrue(metadata.isEmpty)
        XCTAssertEqual(CMTimeCompare(duration, CMTime(value: Int64(plan.frameCount), timescale: 30)), 0)
        let reader = try AVAssetReader(asset: asset)
        let output = AVAssetReaderTrackOutput(track: track,
            outputSettings: [kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA])
        XCTAssertTrue(reader.canAdd(output)); reader.add(output)
        XCTAssertTrue(reader.startReading())
        let context = CIContext(options: [.cacheIntermediates: false])
        var received = 0
        var receiver = initial
        while true {
            let present = try autoreleasepool {
                guard let sample = output.copyNextSampleBuffer() else { return false }
                guard received < plan.frameCount else { throw FTError.malformed("test.video_extra_frame") }
                XCTAssertEqual(CMSampleBufferGetNumSamples(sample), 1)
                XCTAssertEqual(CMTimeCompare(CMSampleBufferGetPresentationTimeStamp(sample), CMTime(value: Int64(received), timescale: 30)), 0)
                // Real macOS decoders return an invalid (0/0) duration for every
                // decoded H.264 frame; contiguous exact stamps plus the asset
                // duration above fix each hold. A reported duration must be 1/30.
                let reported = CMSampleBufferGetDuration(sample)
                if reported.isValid {
                    XCTAssertEqual(CMTimeCompare(reported, CMTime(value: 1, timescale: 30)), 0)
                }
                let pixels = try XCTUnwrap(CMSampleBufferGetImageBuffer(sample))
                XCTAssertEqual(CVPixelBufferGetWidth(pixels), 1024)
                XCTAssertEqual(CVPixelBufferGetHeight(pixels), 1024)
                let decoded = CIImage(cvPixelBuffer: pixels)
                let image = try XCTUnwrap(context.createCGImage(decoded, from: decoded.extent))
                let request = VNDetectBarcodesRequest(); request.symbologies = [.qr]
                try VNImageRequestHandler(cgImage: image, options: [:]).perform([request])
                let results = try XCTUnwrap(request.results)
                XCTAssertEqual(results.count, 1)
                let text = try XCTUnwrap(results.first?.payloadStringValue)
                let address = plan.addresses[received / plan.framesPerSymbol]
                XCTAssertEqual(text, try sender.frame(page: address.page, sequence: address.sequence, using: crypto))
                let frame = try OpticalFrame(text: text)
                if receiver == nil { receiver = OpticalReceiver(selecting: frame) }
                try receiver?.receive(frame, using: crypto)
                received += 1
                return true
            }
            if !present { break }
        }
        XCTAssertEqual(reader.status, .completed)
        XCTAssertEqual(received, plan.frameCount)
        return try XCTUnwrap(receiver)
    }

    private func assertPublishedMovie(_ url: URL, source: OpticalVideoSource, rate: Int) async throws {
        let receiver = try await decodePublishedMovie(url, source: source, rate: rate)
        XCTAssertEqual(try receiver.envelope(using: crypto), source.envelope)
    }

    func testRequestedPiecesMovieCompletesTheOriginalPartialScan() async throws {
        try skipIfSimulatorLacksVisionBarcodeInference()
        let root = try directory()
        defer { try? FileManager.default.removeItem(at: root) }
        let input = try source(bytes: 1000)
        let sender = try OpticalSender(envelope: input.envelope, using: crypto)
        let count = UInt32(try sender.sourcePartCount(page: 0))
        let first = try OpticalFrame(text: sender.frame(page: 0, sequence: 1, using: crypto))
        var partial = OpticalReceiver(selecting: first)
        for sequence in 1...count where sequence != 2 && sequence != count {
            let frame = try OpticalFrame(text: sender.frame(page: 0, sequence: sequence, using: crypto))
            try partial.receive(frame, using: crypto)
        }
        let request = try partial.repairRequest(page: 0)
        XCTAssertEqual(request.sequences, [2, count])
        let url = root.appendingPathComponent("Requested.mp4")
        let renderer = NativeOpticalVideo()
        let receipt = try await renderer.save(source: input, to: url, symbolsPerSecond: 10, repairRequest: request)
        XCTAssertEqual(receipt.symbolCount, 11)
        XCTAssertEqual(receipt.frameCount, 33)
        let recovered = try await decodePublishedMovie(url, source: input, rate: 10,
            repairRequest: request, continuing: partial)
        XCTAssertEqual(try recovered.envelope(using: crypto), input.envelope)
    }

    func testPageSetPublishesTwoNumberedMoviesThatRecoverTheOriginalEnvelope() async throws {
        try skipIfSimulatorLacksVisionBarcodeInference()
        let root = try directory()
        defer { try? FileManager.default.removeItem(at: root) }
        let destination = root.appendingPathComponent("Recordings", isDirectory: true)
        let encrypted = try source(bytes: 40_000)
        let count = try await NativeOpticalVideo.savePageSet(source: encrypted, to: destination, symbolsPerSecond: 10)
        XCTAssertEqual(count, 2)
        let names = try FileManager.default.contentsOfDirectory(atPath: destination.path).sorted()
        XCTAssertEqual(names, ["Page-001.mp4", "Page-002.mp4"])

        // The receiver starts with the last page. Neither filename ordering nor
        // the writer's in-memory symbols participate in reconstruction.
        let partial = try await decodePublishedMovie(destination.appendingPathComponent("Page-002.mp4"),
            source: encrypted, rate: 10, repairPage: 1)
        XCTAssertFalse(partial.isComplete)
        XCTAssertThrowsError(try partial.envelope(using: crypto))
        let complete = try await decodePublishedMovie(destination.appendingPathComponent("Page-001.mp4"),
            source: encrypted, rate: 10, repairPage: 0, continuing: partial)
        XCTAssertEqual(try complete.envelope(using: crypto), encrypted.envelope)
    }

    func testInterruptedPageSetLeavesNoCompletedOrStagingDirectory() async throws {
        let root = try directory()
        defer { try? FileManager.default.removeItem(at: root) }
        let encrypted = try source(bytes: 40_000)
        let destination = root.appendingPathComponent("Interrupted", isDirectory: true)
        do {
            _ = try await NativeOpticalVideo.savePageSet(source: encrypted, to: destination) { _, _ in
                throw CancellationError()
            }
            XCTFail("Interrupted set was published")
        } catch is CancellationError {}
        XCTAssertTrue(try FileManager.default.contentsOfDirectory(atPath: root.path).isEmpty)
    }

    func testPageSetPreservesAnExistingDestinationDirectory() async throws {
        let root = try directory()
        defer { try? FileManager.default.removeItem(at: root) }
        let destination = root.appendingPathComponent("Recordings", isDirectory: true)
        try FileManager.default.createDirectory(at: destination, withIntermediateDirectories: false)
        let occupied = destination.appendingPathComponent("Page-001.mp4")
        let original = Data("previous recording".utf8)
        try original.write(to: occupied, options: .withoutOverwriting)
        let encrypted = try source(bytes: 20)
        do {
            _ = try await NativeOpticalVideo.savePageSet(source: encrypted, to: destination, symbolsPerSecond: 10)
            XCTFail("An existing directory must never be replaced or merged into a new page set")
        } catch {}
        XCTAssertEqual(try Data(contentsOf: occupied), original)
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: destination.path), ["Page-001.mp4"])
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: root.path), ["Recordings"])
    }

    /// FTAG pads plaintext to 4096-byte multiples, so even a 20-byte archive is a
    /// multipart page: every systematic part plus ceil(n/2)+16 repair parts,
    /// then repair parts up to the next prime loop length so a periodic camera
    /// stride still visits every symbol.
    func testH264MoviesHoldEverySymbolForExactlyTenSixAndThreeFrames() async throws {
        try skipIfSimulatorLacksVisionBarcodeInference()
        let root = try directory(), encrypted = try source(bytes: 20)
        let renderer = NativeOpticalVideo()
        let sender = try OpticalSender(envelope: encrypted.envelope, using: crypto)
        let parts = try sender.sourcePartCount(page: 0)
        XCTAssertGreaterThan(parts, 1, "a padded FTAG envelope never fits one QR part")
        let unpadded = parts + (parts + 1) / 2 + 16
        let symbols = try XCTUnwrap(OpticalCadence.primeLength(atLeast: unpadded, atMost: 2 * unpadded))
        for (rate, frames) in [(3, 10), (5, 6), (10, 3)] {
            let url = root.appendingPathComponent("recording-\(rate).mp4")
            let receipt = try await renderer.save(source: encrypted, to: url, symbolsPerSecond: rate)
            XCTAssertEqual(receipt.symbolCount, symbols)
            XCTAssertEqual(receipt.frameCount, receipt.symbolCount * frames)
            XCTAssertEqual(receipt.framesPerSecond, 30)
            XCTAssertEqual(receipt.symbolsPerSecond, rate)
            XCTAssertEqual(receipt.pixelSide, 1024)
            XCTAssertEqual(receipt.durationSeconds, Double(receipt.symbolCount) / Double(rate), accuracy: 0.000001)
            XCTAssertEqual(receipt.byteCount, try Data(contentsOf: url).count)
            try await assertPublishedMovie(url, source: encrypted, rate: rate)
        }
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(at: root, includingPropertiesForKeys: nil).count, 3)
    }

    func testMultipartWorkspaceMovieReconstructsAndNeverOverwritesAnExistingFile() async throws {
        try skipIfSimulatorLacksVisionBarcodeInference()
        let root = try directory(), renderer = NativeOpticalVideo()
        let archive = try AirGapArchive(workspace: WorkspaceDocument(data: sampleManifest()), keys: [], using: crypto)
        let exported = try FTAG.seal(archive, using: crypto)
        let encrypted = try OpticalVideoSource(envelope: exported.envelope)
        let url = root.appendingPathComponent("workspace-backup.mp4")
        let receipt = try await renderer.save(source: encrypted, to: url, symbolsPerSecond: 10)
        XCTAssertGreaterThan(receipt.symbolCount, 1)
        XCTAssertEqual(receipt.frameCount, receipt.symbolCount * 3)
        try await assertPublishedMovie(url, source: encrypted, rate: 10)
        let original = try Data(contentsOf: url)
        XCTAssertNil(original.range(of: Data(exported.code.reveal(using: crypto).utf8)))
        do { _ = try await renderer.save(source: encrypted, to: url); XCTFail("overwrote a validated backup") }
        catch {}
        XCTAssertEqual(try Data(contentsOf: url), original)
        let occupied = root.appendingPathComponent("existing-user-file.mp4"), sentinel = Data("preserve this existing file".utf8)
        try sentinel.write(to: occupied, options: .withoutOverwriting)
        do { _ = try await renderer.save(source: encrypted, to: occupied); XCTFail("overwrote the user's existing file") }
        catch {}
        XCTAssertEqual(try Data(contentsOf: occupied), sentinel)
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(at: root, includingPropertiesForKeys: nil).count, 2)
    }

    func testCancellationRetiresTheCandidateAndAllowsAFreshExport() async throws {
        try skipIfSimulatorLacksVisionBarcodeInference()
        let root = try directory(), renderer = NativeOpticalVideo(), encrypted = try source(bytes: 40000)
        let cancelledURL = root.appendingPathComponent("cancelled.mp4")
        let task = Task { try await renderer.save(source: encrypted, to: cancelledURL, symbolsPerSecond: 3) }
        defer { task.cancel() }
        let deadline = ContinuousClock.now.advanced(by: .seconds(30))
        while !(await renderer.isExporting) {
            guard ContinuousClock.now < deadline else { XCTFail("export did not begin"); return }
            await Task.yield()
        }
        task.cancel()
        do { _ = try await task.value; XCTFail("a cancelled export was published") }
        catch {}
        XCTAssertFalse(FileManager.default.fileExists(atPath: cancelledURL.path))
        XCTAssertTrue(try FileManager.default.contentsOfDirectory(at: root, includingPropertiesForKeys: nil).isEmpty)
        let stillExporting = await renderer.isExporting
        XCTAssertFalse(stillExporting)
        let replacement = root.appendingPathComponent("replacement.mp4")
        let receipt = try await renderer.save(source: source(bytes: 20), to: replacement, symbolsPerSecond: 5)
        XCTAssertEqual(receipt.frameCount, receipt.symbolCount * 6)
        XCTAssertTrue(FileManager.default.fileExists(atPath: replacement.path))
    }

    func testDestinationCreatedDuringEncodingSurvivesFinalPublication() async throws {
        let root = try directory(), renderer = NativeOpticalVideo(), encrypted = try source(bytes: 1000)
        let destination = root.appendingPathComponent("contested.mp4")
        let task = Task { try await renderer.save(source: encrypted, to: destination, symbolsPerSecond: 10) }
        defer { task.cancel() }
        let deadline = ContinuousClock.now.advanced(by: .seconds(30))
        while !(try FileManager.default.contentsOfDirectory(at: root, includingPropertiesForKeys: nil)
            .contains(where: { $0.lastPathComponent.hasPrefix(".ft-video-") })) {
            guard ContinuousClock.now < deadline else { XCTFail("exclusive candidate was not created"); return }
            try await Task.sleep(for: .milliseconds(5))
        }
        let sentinel = Data("another file appeared while the movie was being encoded".utf8)
        try sentinel.write(to: destination, options: .withoutOverwriting)
        do { _ = try await task.value; XCTFail("exclusive publication replaced a concurrent file") }
        catch {}
        XCTAssertEqual(try Data(contentsOf: destination), sentinel)
        // Compare names: the listing reports the physical /private/var path for
        // the /var temporary directory, so whole-URL equality is spelling-dependent.
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(at: root, includingPropertiesForKeys: nil).map(\.lastPathComponent),
                       [destination.lastPathComponent])
    }
}
#endif
