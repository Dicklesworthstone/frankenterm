import Foundation

/// A video accepts an immutable, already-encrypted FTAG envelope. There is no
/// archive, private-key, transfer-code, image, or window-capture input here.
public struct OpticalVideoSource: Sendable {
    let envelope: Data
    public var envelopeByteCount: Int { envelope.count }

    public init(envelope: Data) throws {
        _ = try FTAGHeader(envelope: envelope)
        self.envelope = envelope
    }
}

/// A finite movie uses an exact 30 fps timeline. Each symbol occupies 10, 6, or
/// 3 whole frames; exceeding a limit rejects the movie instead of truncating it.
public struct OpticalVideoPlan: Sendable {
    public static let framesPerSecond = 30
    public static let pixelSide = 1024
    public static let maximumSymbols = 1024
    public static let maximumVideoFrames = 9000
    public static let maximumVideoBytes = 256 * 1024 * 1024
    public static let maximumProcessingSeconds = 600

    public let addresses: [OpticalAnimationPlan.Address]
    public let symbolsPerSecond: Int
    public let framesPerSymbol: Int
    public var symbolCount: Int { addresses.count }
    public var frameCount: Int { symbolCount * framesPerSymbol }
    public var durationSeconds: Double { Double(frameCount) / Double(Self.framesPerSecond) }

    public init(sender: OpticalSender, symbolsPerSecond: Int = 5, repairPage: Int? = nil,
                repairRequest: OpticalRepairRequest? = nil) throws {
        guard [3, 5, 10].contains(symbolsPerSecond) else { throw FTError.malformed("video.symbol_rate") }
        let hold = Self.framesPerSecond / symbolsPerSecond
        // Optional cadence padding must respect the duration budget too. A
        // complete recording that fitted before padding must remain admissible.
        let animation: OpticalAnimationPlan
        do {
            animation = try OpticalAnimationPlan(sender: sender,
                maximumFrames: min(Self.maximumSymbols, Self.maximumVideoFrames / hold),
                repairPage: repairPage, repairRequest: repairRequest)
        } catch FTError.limit("animation.use_live_transfer") {
            throw FTError.limit("video.use_live_transfer")
        }
        addresses = animation.addresses
        self.symbolsPerSecond = symbolsPerSecond
        framesPerSymbol = hold
    }
}

public struct OpticalVideoReceipt: Sendable {
    public let symbolCount: Int
    public let frameCount: Int
    public let symbolsPerSecond: Int
    public let byteCount: Int
    public var framesPerSecond: Int { OpticalVideoPlan.framesPerSecond }
    public var pixelSide: Int { OpticalVideoPlan.pixelSide }
    public var durationSeconds: Double { Double(frameCount) / Double(framesPerSecond) }
}

/// Consumes actual decoded payloads in presentation order. Timestamp units are
/// exact 1/30-second ticks; the native adapter rejects lossy time conversion.
/// The complete expected text set is bounded to 1024 * FTLimit.qrText bytes.
struct OpticalVideoVerifier: Sendable {
    let source: OpticalVideoSource
    let plan: OpticalVideoPlan
    let expectedTexts: [String]
    let repairPage: Int?
    private(set) var receivedFrameCount = 0
    private var receiver: OpticalReceiver?

    init<C: AirGapCryptography>(source: OpticalVideoSource, symbolsPerSecond: Int, repairPage: Int? = nil,
                                repairRequest: OpticalRepairRequest? = nil, using crypto: C) throws {
        let sender = try OpticalSender(envelope: source.envelope, using: crypto)
        self.source = source
        self.repairPage = repairRequest?.pageIndex ?? repairPage
        plan = try OpticalVideoPlan(sender: sender, symbolsPerSecond: symbolsPerSecond,
                                    repairPage: repairPage, repairRequest: repairRequest)
        expectedTexts = try plan.addresses.map { address in
            try Task.checkCancellation()
            return try sender.frame(page: address.page, sequence: address.sequence, using: crypto)
        }
        if let request = repairRequest {
            // Seed the verifier with only the unrequested source columns.
            // Every requested column must come from an actual decoded frame
            // before finish() can verify the reconstructed page against FTAG.
            let requested = Set(request.sequences)
            let count = try sender.sourcePartCount(page: request.pageIndex)
            for sequence in 1...UInt32(count) where !requested.contains(sequence) {
                try Task.checkCancellation()
                let text = try sender.frame(page: request.pageIndex, sequence: sequence, using: crypto)
                let frame = try OpticalFrame(text: text)
                if receiver == nil { receiver = OpticalReceiver(selecting: frame) }
                try receiver?.receive(frame, using: crypto)
            }
        }
    }

    mutating func receive<C: AirGapCryptography>(decodedText: String, presentationFrame: Int,
                                                durationFrames: Int, using crypto: C) throws {
        guard receivedFrameCount < plan.frameCount, presentationFrame == receivedFrameCount,
              durationFrames == 1 else { throw FTError.malformed("video.frame_timing") }
        let symbolIndex = receivedFrameCount / plan.framesPerSymbol
        guard decodedText.utf8.elementsEqual(expectedTexts[symbolIndex].utf8) else { throw FTError.checksum }
        if receivedFrameCount.isMultiple(of: plan.framesPerSymbol) {
            // Feed the recovered text, never the source text, to reconstruction.
            let frame = try OpticalFrame(text: decodedText)
            if receiver == nil { receiver = OpticalReceiver(selecting: frame) }
            try receiver?.receive(frame, using: crypto)
        }
        receivedFrameCount += 1
    }

    func finish<C: AirGapCryptography>(using crypto: C) throws {
        guard receivedFrameCount == plan.frameCount else { throw FTError.malformed("video.frame_count") }
        guard let receiver else { throw FTError.checksum }
        try receiver.verifyRecording(source: source.envelope, repairPage: repairPage, using: crypto)
    }
}

#if canImport(AVFoundation) && canImport(CoreGraphics) && canImport(Vision) && canImport(CryptoKit) && canImport(Darwin)
// AVFoundation's macOS 14-compatible writer/reader APIs predate Swift actor
// annotations. Every native object below stays on this actor, including cancel.
@preconcurrency import AVFoundation
import CoreGraphics
import CoreMedia
import CoreVideo
import Darwin
import Vision

/// Streams ciphertext QR rasters to H.264, decodes every produced video frame,
/// and publishes only after exact timing, symbol, and FTAG reconstruction checks.
/// Source buffers are limited to four 1024-square BGRA buffers. Native codec and
/// Vision calls run serially with a cooperative ten-minute operation deadline.
public actor NativeOpticalVideo {
    private let crypto = AppleCryptography()
    private var operationID: UUID?
    private var expired = false
    private var didPublish = false
    private var activeWriter: AVAssetWriter?
    private var activeReader: AVAssetReader?
    private var activeAsset: AVURLAsset?
    var isExporting: Bool { operationID != nil }

    public init() {}

    public func save(source: OpticalVideoSource, to destination: URL, symbolsPerSecond: Int = 5,
                     repairPage: Int? = nil, repairRequest: OpticalRepairRequest? = nil) async throws -> OpticalVideoReceipt {
        try Task.checkCancellation()
        guard operationID == nil else { throw FTError.unsupported("video.export_in_progress") }
        guard destination.isFileURL, destination.pathExtension.lowercased() == "mp4" else { throw FTError.malformed("video.destination") }
        let id = UUID()
        operationID = id; expired = false; didPublish = false
        let deadline = ContinuousClock.now.advanced(by: .seconds(OpticalVideoPlan.maximumProcessingSeconds))
        let watchdog = Task.detached { [weak self] in
            do { try await Task.sleep(for: .seconds(OpticalVideoPlan.maximumProcessingSeconds)) }
            catch { return }
            await self?.expire(id)
        }
        defer {
            watchdog.cancel()
            cancelNativeWork()
            activeWriter = nil; activeReader = nil; activeAsset = nil
            operationID = nil
        }
        do {
            return try await withTaskCancellationHandler {
                try await produce(source: source, destination: destination, symbolsPerSecond: symbolsPerSecond,
                                  repairPage: repairPage, repairRequest: repairRequest, deadline: deadline)
            } onCancel: {
                Task { await self.cancel(id) }
            }
        } catch {
            // After exclusive rename the final movie is valid and owned by the
            // user. Report durability failure precisely; never call it cancelled
            // or delete a published file when directory synchronization fails.
            if didPublish { throw error }
            if Task.isCancelled { throw FTError.cancelled }
            if expired || ContinuousClock.now >= deadline { throw FTError.limit("video.processing_time") }
            throw error
        }
    }

    /// Publish one verified movie per page. The new directory appears only
    /// after every page has passed the ordinary H.264 decode/QR comparison.
    public static func savePageSet(source: OpticalVideoSource, to destination: URL, symbolsPerSecond: Int = 5,
                                   onPage: @Sendable (Int, Int) async throws -> Void = { _, _ in }) async throws -> Int {
        try Task.checkCancellation()
        guard destination.isFileURL, !destination.lastPathComponent.isEmpty,
              [3, 5, 10].contains(symbolsPerSecond) else { throw FTError.malformed("video.destination") }
        let access = destination.startAccessingSecurityScopedResource()
        defer { if access { destination.stopAccessingSecurityScopedResource() } }
        let parent = destination.deletingLastPathComponent()
        guard !FileManager.default.fileExists(atPath: destination.path) else {
            throw FTError.unsupported("video_set.destination_exists")
        }
        let volume = try parent.resourceValues(forKeys: [.volumeSupportsExclusiveRenamingKey])
        guard volume.volumeSupportsExclusiveRenaming == true else { throw FTError.unsupported("video.atomic_publication") }
        let staging = try makeStagingDirectory(in: parent, prefix: ".ft-video-set-")
        var published = false
        defer { if !published { try? FileManager.default.removeItem(at: staging) } }

        let count = (source.envelopeByteCount + FTLimit.page - 1) / FTLimit.page
        let renderer = NativeOpticalVideo()
        for page in 0..<count {
            try Task.checkCancellation()
            try await onPage(page + 1, count)
            let name = String(format: "Page-%03d.mp4", page + 1)
            do {
                _ = try await renderer.save(source: source, to: staging.appendingPathComponent(name),
                                            symbolsPerSecond: symbolsPerSecond, repairPage: page)
            } catch FTError.unsupported("video.published_durability_unconfirmed") {
                // Only a private staging file was published. The set is still
                // incomplete and must not surface a single-movie success.
                throw FTError.storage
            }
        }
        try Task.checkCancellation()
        try publishExclusively(staging, to: destination)
        published = true
        do { try synchronizePublishedDirectory(parent) }
        catch { throw FTError.unsupported("video_set.published_durability_unconfirmed") }
        return count
    }

    private func expire(_ id: UUID) {
        guard operationID == id else { return }
        expired = true
        cancelNativeWork()
    }

    private func cancel(_ id: UUID) {
        guard operationID == id else { return }
        cancelNativeWork()
    }

    private func cancelNativeWork() {
        if activeWriter?.status == .writing { activeWriter?.cancelWriting() }
        if activeReader?.status == .reading { activeReader?.cancelReading() }
        activeAsset?.cancelLoading()
    }

    private func checkpoint(_ deadline: ContinuousClock.Instant) throws {
        try Task.checkCancellation()
        guard !expired, ContinuousClock.now < deadline else { throw FTError.limit("video.processing_time") }
    }

    private func produce(source: OpticalVideoSource, destination: URL, symbolsPerSecond: Int,
                         repairPage: Int?, repairRequest: OpticalRepairRequest?, deadline: ContinuousClock.Instant) async throws -> OpticalVideoReceipt {
        var verifier = try OpticalVideoVerifier(source: source, symbolsPerSecond: symbolsPerSecond,
                                                repairPage: repairPage, repairRequest: repairRequest, using: crypto)
        let plan = verifier.plan
        for text in verifier.expectedTexts {
            try checkpoint(deadline)
            _ = try FixedQRCode(text: text)
        }
        // The shared profile fixes version, ECC, integer scale, and quiet zone
        // before any source frame is encoded. No SDK chooses a per-frame size.
        let scale = OpticalVideoPlan.pixelSide / FixedQRCodeProfile.ftqr1.rasterSide
        guard scale >= 4 else { throw FTError.limit("video.qr_scale") }
        let access = destination.startAccessingSecurityScopedResource()
        defer { if access { destination.stopAccessingSecurityScopedResource() } }
        let parent = destination.deletingLastPathComponent()
        guard !FileManager.default.fileExists(atPath: destination.path) else { throw FTError.unsupported("video.choose_new_filename") }
        let volume = try parent.resourceValues(forKeys: [.volumeSupportsExclusiveRenamingKey])
        guard volume.volumeSupportsExclusiveRenaming == true else { throw FTError.unsupported("video.atomic_publication") }

        // AVAssetWriter requires a nonexistent output file. An exclusively
        // created, owner-only directory reserves its candidate without a race.
        let temporary = try Self.makeStagingDirectory(in: parent, prefix: ".ft-video-")
        defer {
            cancelNativeWork()
            try? FileManager.default.removeItem(at: temporary)
        }
        let candidate = temporary.appendingPathComponent("candidate.mp4")
        let writer = try AVAssetWriter(outputURL: candidate, fileType: .mp4)
        activeWriter = writer
        writer.metadata = []
        writer.movieTimeScale = CMTimeScale(OpticalVideoPlan.framesPerSecond)
        writer.shouldOptimizeForNetworkUse = false
        let settings: [String: Any] = [
            AVVideoCodecKey: AVVideoCodecType.h264,
            AVVideoWidthKey: OpticalVideoPlan.pixelSide,
            AVVideoHeightKey: OpticalVideoPlan.pixelSide,
            AVVideoColorPropertiesKey: [AVVideoColorPrimariesKey: AVVideoColorPrimaries_ITU_R_709_2,
                                       AVVideoTransferFunctionKey: AVVideoTransferFunction_ITU_R_709_2,
                                       AVVideoYCbCrMatrixKey: AVVideoYCbCrMatrix_ITU_R_709_2],
            AVVideoCompressionPropertiesKey: [AVVideoAverageBitRateKey: 6_000_000,
                AVVideoProfileLevelKey: AVVideoProfileLevelH264HighAutoLevel,
                AVVideoExpectedSourceFrameRateKey: OpticalVideoPlan.framesPerSecond,
                AVVideoMaxKeyFrameIntervalKey: plan.framesPerSymbol,
                AVVideoAllowFrameReorderingKey: false]
        ]
        guard writer.canApply(outputSettings: settings, forMediaType: .video) else { throw FTError.unsupported("video.h264_profile") }
        let input = AVAssetWriterInput(mediaType: .video, outputSettings: settings)
        input.expectsMediaDataInRealTime = false
        input.mediaTimeScale = CMTimeScale(OpticalVideoPlan.framesPerSecond)
        input.metadata = []; input.transform = .identity
        let attributes: [String: Any] = [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA,
            kCVPixelBufferWidthKey as String: OpticalVideoPlan.pixelSide,
            kCVPixelBufferHeightKey as String: OpticalVideoPlan.pixelSide,
            kCVPixelBufferCGImageCompatibilityKey as String: true,
            kCVPixelBufferCGBitmapContextCompatibilityKey as String: true,
            kCVPixelBufferIOSurfacePropertiesKey as String: [:]
        ]
        let adaptor = AVAssetWriterInputPixelBufferAdaptor(assetWriterInput: input, sourcePixelBufferAttributes: attributes)
        guard writer.canAdd(input) else { throw FTError.unsupported("video.writer_input") }
        writer.add(input)
        guard writer.startWriting() else { throw FTError.unsupported("video.encoder_unavailable") }
        writer.startSession(atSourceTime: .zero)
        guard let pool = adaptor.pixelBufferPool else { throw FTError.unsupported("video.pixel_buffer_pool") }
        for (symbolIndex, text) in verifier.expectedTexts.enumerated() {
            try checkpoint(deadline)
            let buffer = try await buffer(from: pool, deadline: deadline)
            try autoreleasepool { try Self.draw(text: text, into: buffer) }
            // The buffer is immutable for every hold and while retained by the
            // encoder. There is no interpolation or crossfade between symbols.
            for heldFrame in 0..<plan.framesPerSymbol {
                while !input.isReadyForMoreMediaData {
                    try checkpoint(deadline)
                    guard writer.status == .writing else { throw FTError.storage }
                    try await Task.sleep(for: .milliseconds(5))
                }
                try checkpoint(deadline)
                let frame = symbolIndex * plan.framesPerSymbol + heldFrame
                guard adaptor.append(buffer, withPresentationTime: time(frame)) else { throw FTError.storage }
                _ = try fileSize(candidate)
            }
        }
        input.markAsFinished()
        writer.endSession(atSourceTime: time(plan.frameCount))
        // The callback captures no native state. Polling the terminal status
        // permits bounded cancellation instead of an uninterruptible await.
        writer.finishWriting(completionHandler: {})
        while writer.status == .writing {
            try checkpoint(deadline)
            _ = try fileSize(candidate)
            try await Task.sleep(for: .milliseconds(10))
        }
        guard writer.status == .completed else { throw FTError.storage }
        let file = try FileHandle(forWritingTo: candidate)
        do { try file.synchronize(); try file.close() }
        catch { try? file.close(); throw error }
        let bytes = try fileSize(candidate)
        try await verify(candidate: candidate, verifier: &verifier, deadline: deadline)
        try checkpoint(deadline)
        guard try fileSize(candidate) == bytes else { throw FTError.checksum }
        // RENAME_EXCL combines publication and destination absence in one
        // filesystem operation, preserving a file created during encoding too.
        try Self.publishExclusively(candidate, to: destination)
        didPublish = true
        try Self.synchronizePublishedDirectory(parent)
        return .init(symbolCount: plan.symbolCount, frameCount: plan.frameCount,
                     symbolsPerSecond: plan.symbolsPerSecond, byteCount: bytes)
    }

    private func time(_ frame: Int) -> CMTime {
        CMTime(value: Int64(frame), timescale: CMTimeScale(OpticalVideoPlan.framesPerSecond))
    }

    private static func makeStagingDirectory(in parent: URL, prefix: String) throws -> URL {
        let directory = parent.appendingPathComponent(prefix + UUID().uuidString + ".partial", isDirectory: true)
        let created = directory.withUnsafeFileSystemRepresentation { path in
            guard let path else { return false }
            return Darwin.mkdir(path, 0o700) == 0
        }
        guard created else { throw FTError.storage }
        return directory
    }

    private static func publishExclusively(_ candidate: URL, to destination: URL) throws {
        let published = candidate.withUnsafeFileSystemRepresentation { from in
            destination.withUnsafeFileSystemRepresentation { to in
                guard let from, let to else { return false }
                return Darwin.renamex_np(from, to, UInt32(RENAME_EXCL)) == 0
            }
        }
        guard published else { throw FTError.unsupported("video.atomic_publication") }
    }

    private static func synchronizePublishedDirectory(_ directory: URL) throws {
        let descriptor = directory.withUnsafeFileSystemRepresentation { path -> Int32 in
            guard let path else { return -1 }
            return Darwin.open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC)
        }
        guard descriptor >= 0 else { throw FTError.unsupported("video.published_durability_unconfirmed") }
        defer { _ = Darwin.close(descriptor) }
        guard Darwin.fsync(descriptor) == 0 else { throw FTError.unsupported("video.published_durability_unconfirmed") }
    }

    private func fileSize(_ url: URL) throws -> Int {
        // URL resource values may be cached while the encoder grows the file.
        let attributes = try FileManager.default.attributesOfItem(atPath: url.path)
        guard attributes[.type] as? FileAttributeType == .typeRegular,
              let size = attributes[.size] as? NSNumber,
              size.uint64Value <= UInt64(OpticalVideoPlan.maximumVideoBytes) else { throw FTError.limit("video.bytes") }
        return Int(size.uint64Value)
    }

    private func buffer(from pool: CVPixelBufferPool, deadline: ContinuousClock.Instant) async throws -> CVPixelBuffer {
        let bound = [kCVPixelBufferPoolAllocationThresholdKey as String: 4] as CFDictionary
        while true {
            try checkpoint(deadline)
            var result: CVPixelBuffer?
            let status = CVPixelBufferPoolCreatePixelBufferWithAuxAttributes(kCFAllocatorDefault, pool, bound, &result)
            if status == kCVReturnSuccess, let result { return result }
            guard status == kCVReturnWouldExceedAllocationThreshold else { throw FTError.storage }
            guard activeWriter?.status == .writing else { throw FTError.storage }
            try await Task.sleep(for: .milliseconds(5))
        }
    }

    // Pure pixel fill is static so the autorelease-pool closure around it never
    // captures the actor (an actor-isolated closure holding the pixel buffer is
    // rejected by Swift 6 region isolation when passed to `autoreleasepool`).
    private static func draw(text: String, into buffer: CVPixelBuffer) throws {
        let side = OpticalVideoPlan.pixelSide
        let raster = try FixedQRCode(text: text).raster(pixelSide: side)
        guard raster.moduleScale >= 4,
              CVPixelBufferGetPixelFormatType(buffer) == kCVPixelFormatType_32BGRA,
              CVPixelBufferGetWidth(buffer) == side, CVPixelBufferGetHeight(buffer) == side,
              CVPixelBufferLockBaseAddress(buffer, []) == kCVReturnSuccess else { throw FTError.storage }
        defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
        let rowBytes = CVPixelBufferGetBytesPerRow(buffer)
        guard rowBytes >= side * 4, let address = CVPixelBufferGetBaseAddress(buffer) else { throw FTError.storage }
        let output = address.assumingMemoryBound(to: UInt8.self)
        raster.pixels.withUnsafeBytes { source in
            let input = source.bindMemory(to: UInt8.self)
            for y in 0..<side {
                for x in 0..<side {
                    let shade = input[y * side + x], offset = y * rowBytes + x * 4
                    output[offset] = shade; output[offset + 1] = shade; output[offset + 2] = shade
                    output[offset + 3] = 255
                }
            }
        }
    }

    private func verify(candidate: URL, verifier: inout OpticalVideoVerifier,
                        deadline: ContinuousClock.Instant) async throws {
        _ = try fileSize(candidate)
        let asset = AVURLAsset(url: candidate, options: [AVURLAssetPreferPreciseDurationAndTimingKey: true])
        activeAsset = asset
        let tracks = try await asset.load(.tracks)
        let duration = try await asset.load(.duration)
        let metadata = try await asset.load(.metadata)
        try checkpoint(deadline)
        guard tracks.count == 1, let track = tracks.first, track.mediaType == .video,
              metadata.isEmpty, CMTimeCompare(duration, time(verifier.plan.frameCount)) == 0 else { throw FTError.malformed("video.tracks_or_duration") }
        let size = try await track.load(.naturalSize)
        let transform = try await track.load(.preferredTransform)
        let trackMetadata = try await track.load(.metadata)
        let descriptions = try await track.load(.formatDescriptions)
        let range = try await track.load(.timeRange)
        try checkpoint(deadline)
        guard size == CGSize(width: OpticalVideoPlan.pixelSide, height: OpticalVideoPlan.pixelSide), transform.isIdentity,
              trackMetadata.isEmpty, descriptions.count == 1, let format = descriptions.first,
              CMFormatDescriptionGetMediaSubType(format) == kCMVideoCodecType_H264,
              CMTimeCompare(range.start, .zero) == 0, CMTimeCompare(range.duration, duration) == 0 else { throw FTError.malformed("video.track_profile") }
        let reader = try AVAssetReader(asset: asset)
        activeReader = reader
        let output = AVAssetReaderTrackOutput(track: track, outputSettings: [kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA])
        output.alwaysCopiesSampleData = false
        guard reader.canAdd(output) else { throw FTError.unsupported("video.reader_output") }
        reader.add(output)
        guard reader.startReading() else { throw FTError.unsupported("video.decoder_unavailable") }
        let crypto = self.crypto
        while true {
            try checkpoint(deadline)
            let hasFrame: Bool = try autoreleasepool {
                guard let sample = output.copyNextSampleBuffer() else { return false }
                guard CMSampleBufferGetNumSamples(sample) == 1,
                      let pixels = CMSampleBufferGetImageBuffer(sample),
                      CVPixelBufferGetWidth(pixels) == OpticalVideoPlan.pixelSide,
                      CVPixelBufferGetHeight(pixels) == OpticalVideoPlan.pixelSide,
                      CVPixelBufferGetDataSize(pixels) <= OpticalVideoPlan.pixelSide * OpticalVideoPlan.pixelSide * 8 else { throw FTError.malformed("video.decoded_frame") }
                let presentation = try Self.exactTick(CMSampleBufferGetPresentationTimeStamp(sample))
                // macOS 26 AVAssetReader decodes H.264 with exact presentation
                // stamps but an invalid (0/0) duration on every frame. A frame's
                // hold is then fixed by the verifier's contiguity check (frame n
                // presents at tick n, none missing or repeated) plus the asset and
                // track durations checked above (exactly frameCount ticks). A
                // duration the decoder does report must still be exactly one tick.
                let reported = CMSampleBufferGetDuration(sample)
                let hold = reported.isValid ? try Self.exactTick(reported) : 1
                let request = VNDetectBarcodesRequest(); request.symbologies = [.qr]
                try VNImageRequestHandler(cvPixelBuffer: pixels, options: [:]).perform([request])
                guard let results = request.results, results.count == 1,
                      let decoded = results[0].payloadStringValue else { throw FTError.malformed("video.qr_decode") }
                try verifier.receive(decodedText: decoded, presentationFrame: presentation, durationFrames: hold, using: crypto)
                return true
            }
            if !hasFrame { break }
            // Permit the deadline/cancel actor messages to run even when native
            // decoding can deliver many frames without waiting for input.
            await Task.yield()
        }
        guard reader.status == .completed else { throw FTError.malformed("video.decode_incomplete") }
        try verifier.finish(using: crypto)
    }

    private static func exactTick(_ value: CMTime) throws -> Int {
        guard value.isNumeric, value.epoch == 0 else { throw FTError.malformed("video.frame_timing") }
        let tick = CMTimeConvertScale(value, timescale: CMTimeScale(OpticalVideoPlan.framesPerSecond), method: .default)
        guard tick.value >= 0, tick.value <= Int64(OpticalVideoPlan.maximumVideoFrames),
              CMTimeCompare(value, tick) == 0 else { throw FTError.malformed("video.frame_timing") }
        return Int(tick.value)
    }
}
#endif
