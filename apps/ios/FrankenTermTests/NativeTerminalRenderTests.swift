import XCTest
import UIKit
@preconcurrency import MetalKit
@testable import FrankenTermKit
import FrankenTermTerminal

// Hosted in the FrankenTerm app so the renderer loads the app's bundled
// background.metal/text.metal. Frames come from the real Rust engine
// (FrankenTermTerminal's XCFramework); nothing here is a fixture frame.

private actor InertTransport: TerminalByteTransport {
    nonisolated let identity: TerminalConnectionIdentity
    init() throws {
        identity = try .init(workspaceID: "render-test", machineID: "machine", routeID: "direct",
                             routeRevision: 1, transportID: UUID(), channelID: UUID())
    }
    private var output = Data()
    private var closed = false
    func writeSome(_ bytes: Data) -> TerminalTransportWrite { output += bytes; return .accepted(bytes.count) }
    func close() { closed = true }
    func written() -> Data { output }
    func isClosed() -> Bool { closed }
}

@MainActor
private final class WithheldTerminalDrawables: NativeTerminalDrawableProviding {
    var alwaysUnavailable = false
    private var remainingRefusals: Int
    private(set) var attempts = 0
    init(refusals: Int = 0) { remainingRefusals = refusals }
    func acquire(in view: MTKView) -> (descriptor: MTLRenderPassDescriptor, drawable: any CAMetalDrawable)? {
        attempts += 1
        if alwaysUnavailable { return nil }
        if remainingRefusals > 0 { remainingRefusals -= 1; return nil }
        return NativeTerminalDrawables().acquire(in: view)
    }
}

private actor RenderFrameDelivery: TerminalModelDelivery {
    private var frame: Data?
    func present(_ presentation: TerminalModelPresentation, source: TerminalSource) async throws {
        switch presentation {
        case let .frame(bytes): frame = bytes
        case let .unavailable(error): throw error
        }
    }
    func receive(_ outcomes: [TerminalInputOutcome], source: TerminalSource) async throws {}
    func latestFrame() throws -> Data {
        guard let frame else { throw TerminalRenderError.unavailable }
        return frame
    }
}

private struct Snapshot {
    let image: UIImage, bytes: [UInt8], width: Int, height: Int
    func pixel(_ x: Int, _ y: Int) -> (Int, Int, Int) {
        let index = (y * width + x) * 4
        return (Int(bytes[index]), Int(bytes[index + 1]), Int(bytes[index + 2]))
    }
    func isLight(_ x: Int, _ y: Int) -> Bool {
        let (r, g, b) = pixel(x, y)
        return r > 150 && g > 150 && b > 150
    }
}

@MainActor
final class NativeTerminalRenderTests: XCTestCase {
    private var model: NativeTerminalModel?
    private var view: NativeTerminalRenderView?
    private var renderedFontName: String?
    override func tearDown() async throws {
        view?.removeFromSuperview(); view = nil
        try? model?.close(); model = nil
    }

    /// Feeds `output` to the real engine, draws its frame through Metal in the
    /// host app's window, and returns a 1x snapshot plus the drawn caret.
    private func render(_ output: String, name: String,
                        configuration: NativeTerminalRenderConfiguration = .init(),
                        powerPolicy: TerminalRenderPowerPolicy? = nil,
                        drawables: (any NativeTerminalDrawableProviding)? = nil,
                        columns: UInt32 = 40, rows: UInt32 = 12) async throws -> (Snapshot, NativeTerminalCaret?) {
        let coordinator = try TerminalInputCoordinator()
        let source = try await coordinator.attach(InertTransport())
        let model = try NativeTerminalModel(source: source, geometry: .init(columns: columns, rows: rows), scrollbackRows: 16)
        self.model = model
        try model.feed(Data(output.utf8))
        let frame = try model.captureFrame(viewportTop: nil)

        view?.removeFromSuperview()
        let view: NativeTerminalRenderView
        if let drawables {
            view = try await NativeTerminalRenderView(source: source, bundle: .main,
                configuration: configuration, drawables: drawables)
        } else {
            view = try await NativeTerminalRenderView(source: source, bundle: .main, configuration: configuration)
        }
        self.view = view
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        let window = try XCTUnwrap(scenes.flatMap(\.windows).first { $0.isKeyWindow } ?? scenes.first?.windows.first)
        view.frame = CGRect(x: 0, y: 0, width: min(window.bounds.width, 402), height: 260)
        window.addSubview(view)
        let drawn = expectation(description: "a submitted Metal command buffer completed")
        drawn.assertForOverFulfill = false
        var failure: TerminalRenderError?, caret: NativeTerminalCaret?
        renderedFontName = nil
        view.onAppearance = { [weak self] font, _ in
            self?.renderedFontName = font.fontName
            drawn.fulfill()
        }
        view.onCaret = { caret = $0 }
        view.onFailure = { failure = $0 }
        // Apply after window attachment refreshes system policy and before the
        // first frame; no older GPU completion can satisfy this baseline draw.
        if let powerPolicy { view.applyPowerPolicy(powerPolicy) }
        try view.submit(frame, source: source)
        await fulfillment(of: [drawn], timeout: 20)
        XCTAssertNil(failure)

        let format = UIGraphicsImageRendererFormat(); format.scale = 1
        let image = UIGraphicsImageRenderer(bounds: view.bounds, format: format).image { _ in
            _ = view.drawHierarchy(in: view.bounds, afterScreenUpdates: true)
        }
        let cgImage = try XCTUnwrap(image.cgImage)
        let width = cgImage.width, height = cgImage.height
        var bytes = [UInt8](repeating: 0, count: width * height * 4)
        let context = try XCTUnwrap(CGContext(data: &bytes, width: width, height: height, bitsPerComponent: 8,
            bytesPerRow: width * 4, space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue))
        context.draw(cgImage, in: CGRect(x: 0, y: 0, width: width, height: height))
        let attachment = XCTAttachment(image: image)
        attachment.name = name; attachment.lifetime = .keepAlways
        add(attachment)
        return (Snapshot(image: image, bytes: bytes, width: width, height: height), caret)
    }


    private func waitFor(_ description: String, _ condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now.advanced(by: .seconds(10))
        while !condition(), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertTrue(condition(), description)
    }

    private func drainInput(_ coordinator: TerminalInputCoordinator, source: TerminalSource) async throws {
        for _ in 0..<128 {
            if try await coordinator.drainOne(source) == .idle { return }
        }
        XCTFail("bounded test input did not drain")
    }

    func testRemountingAnAlreadyActiveRendererDrawsTheRetainedFrameAndCaret() async throws {
        _ = try await render("\u{1b}[2 qREADY", name: "before-remount")
        let view = try XCTUnwrap(self.view), window = try XCTUnwrap(view.window)
        view.removeFromSuperview()
        var caret: NativeTerminalCaret?
        view.onCaret = { caret = $0 }
        // The scene can select this live terminal while its canvas is still detached.
        view.setSceneActive(true)
        XCTAssertNil(caret)
        window.addSubview(view)
        try await waitFor("remounting the same size must restore the input caret without new SSH output") { caret != nil }
    }

    func testIdleTerminalRecoversAfterMissingDrawablesWithoutAnotherOutputOrLayout() async throws {
        var configuration = NativeTerminalRenderConfiguration()
        configuration.cursorBlink = false
        let drawables = WithheldTerminalDrawables(refusals: 3)
        let (shot, _) = try await render("The prompt has no more output", name: "drawable-recovery",
            configuration: configuration, drawables: drawables)
        let view = try XCTUnwrap(view), frame = try XCTUnwrap(view.admittedFrame)
        XCTAssertGreaterThanOrEqual(drawables.attempts, 4)
        XCTAssertFalse(view.isDisplayStalled)
        XCTAssertTrue(frame.readableText.contains("The prompt has no more output"))
        XCTAssertTrue((0..<shot.height).contains { y in (0..<shot.width).contains { shot.isLight($0, y) } },
            "the retained canonical frame must actually reach the real Metal surface")
        let attempts = drawables.attempts
        try await Task.sleep(for: .milliseconds(300))
        XCTAssertEqual(drawables.attempts, attempts, "successful recovery must return a steady prompt to sleep")
    }

    func testDrawableRetryStopsOnDeactivationAndRetirementAndResumesTheRetainedScreen() async throws {
        var configuration = NativeTerminalRenderConfiguration()
        configuration.cursorBlink = false
        let drawables = WithheldTerminalDrawables()
        _ = try await render("Initial screen", name: "drawable-lifecycle",
            configuration: configuration, drawables: drawables)
        let view = try XCTUnwrap(view), model = try XCTUnwrap(model)
        drawables.alwaysUnavailable = true
        let initialAttempts = drawables.attempts
        try model.feed(Data("\r\nRetained through deactivation".utf8))
        try view.submit(model.captureFrame(viewportTop: nil), source: view.source)
        try await waitFor("a missing drawable must start recovery") { drawables.attempts > initialAttempts }
        view.setSceneActive(false)
        let inactiveAttempts = drawables.attempts
        try await Task.sleep(for: .milliseconds(300))
        XCTAssertEqual(drawables.attempts, inactiveAttempts)
        XCTAssertFalse(view.isDisplayStalled)
        XCTAssertNil(view.pointerProjection)

        let resumed = expectation(description: "retained frame presented after reactivation")
        resumed.assertForOverFulfill = false
        view.onAppearance = { _, _ in resumed.fulfill() }
        drawables.alwaysUnavailable = false
        view.setSceneActive(true)
        await fulfillment(of: [resumed], timeout: 20)
        XCTAssertTrue(view.admittedFrame?.readableText.contains("Retained through deactivation") == true)

        drawables.alwaysUnavailable = true
        let resumedAttempts = drawables.attempts
        try model.feed(Data("\r\nRetire with a pending retry".utf8))
        try view.submit(model.captureFrame(viewportTop: nil), source: view.source)
        try await waitFor("second missing drawable must start recovery") { drawables.attempts > resumedAttempts }
        view.retire()
        let retiredAttempts = drawables.attempts
        view.setSceneActive(true)
        try await Task.sleep(for: .milliseconds(300))
        XCTAssertEqual(drawables.attempts, retiredAttempts)
        XCTAssertFalse(view.isDisplayStalled)
        XCTAssertNil(view.admittedFrame)
    }

    func testExhaustedDrawableRecoveryKeepsTheSessionAndOffersATappableLocalRetry() async throws {
        let coordinator = try TerminalInputCoordinator()
        let transport = try InertTransport()
        let source = try await coordinator.attach(transport)
        let model = try NativeTerminalModel(source: source, geometry: .init(columns: 40, rows: 12), scrollbackRows: 16)
        self.model = model
        let delivery = RenderFrameDelivery()
        let runtime = TerminalModelRuntime(model: model, coordinator: coordinator, delivery: delivery)
        let stream = try await coordinator.makeStream(sceneID: UUID())
        let focus = try await coordinator.changeFocus(stream, to: source)
        let keyboard = try TerminalKeyboardSession(focus: focus, coordinator: coordinator, encoder: runtime)
        var configuration = NativeTerminalRenderConfiguration()
        configuration.cursorBlink = false
        let drawables = WithheldTerminalDrawables()
        let terminal = try await NativeTerminalView(session: keyboard, bundle: .main,
            configuration: configuration, readOnly: false, drawables: drawables)
        let view = terminal.renderer
        self.view = view
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        let window = try XCTUnwrap(scenes.flatMap(\.windows).first { $0.isKeyWindow } ?? scenes.first?.windows.first)
        terminal.frame = CGRect(x: 0, y: 0, width: min(window.bounds.width, 402), height: 260)
        window.addSubview(terminal)
        terminal.setSceneActive(true)
        terminal.layoutIfNeeded()
        defer { terminal.retire(); terminal.removeFromSuperview() }
        var failure: Error?
        terminal.onFailure = { failure = $0 }
        try await runtime.receive(.init(output: Data("Ready".utf8)), source: source)
        try terminal.submit(try await delivery.latestFrame(), source: source)
        try await waitFor("real Metal completion must enable the source-matching input") { terminal.input.isEditable }

        drawables.alwaysUnavailable = true
        try await runtime.receive(.init(output: Data("\r\nWaiting for a drawable".utf8)), source: source)
        try terminal.submit(try await delivery.latestFrame(), source: source)
        try await waitFor("persistent drawable refusal must expose recovery and stop scheduling") { view.isDisplayStalled }
        XCTAssertNil(failure, "display pressure must not enter the session-closing failure callback")
        XCTAssertNil(view.pointerProjection)
        XCTAssertFalse(terminal.input.isEditable)
        XCTAssertTrue(keyboard.acceptsInput, "presentation recovery must preserve the session's input identity")

        terminal.input.insertText("unseen")
        await keyboard.waitUntilSettled()
        try await drainInput(coordinator, source: source)
        let hiddenInput = await transport.written()
        XCTAssertTrue(hiddenInput.isEmpty, "the temporary-redraw input exception cannot admit blind input after exhaustion")
        let wasClosed = await transport.isClosed()
        XCTAssertFalse(wasClosed, "a missing drawable must not close the SSH transport")

        let attempts = drawables.attempts
        for index in 0..<32 {
            try await runtime.receive(.init(output: Data("\r\nnewest-\(index)".utf8)), source: source)
            try terminal.submit(try await delivery.latestFrame(), source: source)
        }
        view.draw() // an external draw request must not bypass the exhausted budget
        try await Task.sleep(for: .milliseconds(300))
        XCTAssertEqual(drawables.attempts, attempts, "new output cannot keep a permanently unavailable display awake")

        terminal.layoutIfNeeded()
        let button = try XCTUnwrap(view.accessibilityElements?.first as? UIButton)
        XCTAssertEqual(button.accessibilityIdentifier, "terminal.display.retry")
        let point = button.convert(CGPoint(x: button.bounds.midX, y: button.bounds.midY), to: terminal)
        XCTAssertTrue(terminal.hitTest(point, with: nil) === button,
            "the transparent input view must not cover the renderer's recovery control")
        button.sendActions(for: .touchUpInside)
        XCTAssertTrue(view.isDisplayStalled, "starting a retry cannot prove the terminal is visible")
        XCTAssertFalse(button.isEnabled, "repeated taps cannot replenish an ongoing recovery burst")
        XCTAssertFalse(terminal.input.isEditable)
        try await waitFor("explicit retry must attempt the prepared screen") { drawables.attempts > attempts }
        terminal.input.insertText("still unseen")
        await keyboard.waitUntilSettled()
        try await drainInput(coordinator, source: source)
        let retryInput = await transport.written()
        XCTAssertTrue(retryInput.isEmpty, "input stays fenced while an explicit retry still cannot draw")
        try await waitFor("a failed retry must offer another explicit attempt") { button.isEnabled }
        XCTAssertTrue(view.isDisplayStalled)
        XCTAssertNil(failure)
        drawables.alwaysUnavailable = false
        button.sendActions(for: .touchUpInside)
        try await waitFor("explicit retry must draw the newest retained frame and reopen its input") {
            !view.isDisplayStalled && terminal.input.isEditable
                && view.admittedFrame?.readableText.contains("newest-31") == true
        }
        XCTAssertNil(failure)
        XCTAssertEqual(view.admittedFrame?.source, source)
        terminal.input.insertText("after")
        await keyboard.waitUntilSettled()
        try await drainInput(coordinator, source: source)
        let recoveredInput = await transport.written()
        XCTAssertEqual(recoveredInput, Data("after".utf8), "only fresh input is admitted after display recovery")
        terminal.retire()
        await keyboard.waitUntilSuspended()
        try await runtime.close()
    }

    func testCanonicalTerminalFrameIsDrawnThroughMetal() async throws {
        let (shot, _) = try await render(
            "\u{1b}[1;32mFrankenTerm\u{1b}[0m on iOS: Rust parser -> Metal\r\n"
            + "\u{1b}[30;41m  red  \u{1b}[0m \u{1b}[30;42m green \u{1b}[0m \u{1b}[30;44m blue \u{1b}[0m\r\n"
            + "unicode: \u{00e9}\u{00e8} \u{4f60}\u{597d} \u{2603}\r\n$ ", name: "canonical-terminal-metal-frame")
        XCTAssertEqual(renderedFontName, NativeTerminalRenderConfiguration().fontName,
                       "The default configuration must name the actual PostScript face used for drawing")
        // The SGR 41/42/44 runs paint saturated red, green and blue cell
        // backgrounds; the default background is dark. Count each.
        var red = 0, green = 0, blue = 0, light = 0
        for y in 0..<shot.height {
            for x in 0..<shot.width {
                let (r, g, b) = shot.pixel(x, y)
                if r > 150 && g < 110 && b < 110 { red += 1 }
                if g > 150 && r < 110 && b < 110 { green += 1 }
                if b > 150 && r < 110 && g < 130 { blue += 1 }
                if shot.isLight(x, y) { light += 1 }
            }
        }
        XCTAssertGreaterThan(red, 200, "SGR 41 background cells were not drawn")
        XCTAssertGreaterThan(green, 200, "SGR 42 background cells were not drawn")
        XCTAssertGreaterThan(blue, 200, "SGR 44 background cells were not drawn")
        XCTAssertGreaterThan(light, 50, "default-foreground glyphs were not rasterized")
    }

    func testExportedFamilyAndFaceReachTheActualMetalGlyphFont() async throws {
        let installed = try XCTUnwrap(UIFont(name: "PragmasevkaNF-Italic", size: 12))
        let request = WorkspaceDocument.Font(family: installed.familyName, face: installed.fontName,
                                            pointSize: 30, fallbacks: [], variations: [:])
        let resolved = NativeTerminalFonts.resolve(request)
        XCTAssertEqual(resolved.primary.postScriptName, installed.fontName)
        XCTAssertTrue(resolved.notices.isEmpty)
        var configuration = NativeTerminalRenderConfiguration()
        configuration.fontName = resolved.primary.postScriptName
        configuration.fallbackFontNames = resolved.fallbackNames
        configuration.fontPointSize = 14
        let (shot, _) = try await render("Machine-specific font: MWi 0123", name: "exported-machine-font",
                                         configuration: configuration)
        XCTAssertEqual(renderedFontName, installed.fontName, "the completed draw must use the requested face")
        XCTAssertEqual(view?.configuration.fontPointSize, 14, "desktop point size does not replace phone zoom")
        XCTAssertTrue((0..<shot.height).contains { y in (0..<shot.width).contains { shot.isLight($0, y) } })
    }

    func testExportedStyleNameResolvesTheInstalledItalicFace() throws {
        let installed = try XCTUnwrap(UIFont(name: "PragmasevkaNF-Italic", size: 12))
        let request = WorkspaceDocument.Font(family: installed.familyName, face: "Italic",
                                            pointSize: nil, fallbacks: [], variations: [:])
        let resolved = NativeTerminalFonts.resolve(request)
        XCTAssertEqual(resolved.primary.postScriptName, installed.fontName)
        XCTAssertTrue(resolved.notices.isEmpty)
    }

    func testUnavailableExportedFontUsesTheDisclosedBundledSubstitution() async throws {
        let request = WorkspaceDocument.Font(family: "FrankenTerm-Missing-Font-7FC27D", face: nil,
                                            pointSize: nil, fallbacks: [], variations: [:])
        let resolved = NativeTerminalFonts.resolve(request)
        XCTAssertEqual(resolved.primary.postScriptName, "PragmasevkaNF")
        XCTAssertTrue(resolved.notices.contains { $0.contains(request.family) && $0.contains(resolved.primary.familyName) })
        var configuration = NativeTerminalRenderConfiguration()
        configuration.fontName = resolved.primary.postScriptName
        configuration.fallbackFontNames = resolved.fallbackNames
        _ = try await render("Readable installed fallback", name: "missing-machine-font", configuration: configuration)
        XCTAssertEqual(renderedFontName, resolved.primary.postScriptName)
    }

    func testOrdinaryCellsKeepAnExplicitItalicBaseFace() async throws {
        var configuration = NativeTerminalRenderConfiguration()
        configuration.fontName = "PragmasevkaNF-Italic"
        configuration.cursorBlink = false
        let text = "\u{1b}[?25lMWi ff 0123"
        let (plain, _) = try await render(text, name: "italic-base-ordinary-cells", configuration: configuration)
        let (emphasized, _) = try await render("\u{1b}[3m" + text,
            name: "italic-base-emphasized-cells", configuration: configuration)
        XCTAssertEqual(plain.width, emphasized.width)
        XCTAssertEqual(plain.height, emphasized.height)
        XCTAssertEqual(plain.bytes, emphasized.bytes,
            "ordinary cells in an italic base face must not silently become the regular face")
    }

    func testMemoryWarningReclaimsIdleCachesAndPreservesPendingTerminalOutput() async throws {
        var configuration = NativeTerminalRenderConfiguration()
        configuration.cursorBlink = false
        _ = try await render("Before memory pressure", name: "before-memory-pressure", configuration: configuration)
        let view = try XCTUnwrap(view), model = try XCTUnwrap(model)
        let original = try XCTUnwrap(view.admittedFrame)
        let cachedBefore = await view.cachedGPUResourceCount()
        XCTAssertGreaterThan(cachedBefore, 0)

        for _ in 0..<32 {
            NotificationCenter.default.post(name: UIApplication.didReceiveMemoryWarningNotification, object: nil)
        }
        let cachedAfter = await view.cachedGPUResourceCount()
        XCTAssertEqual(cachedAfter, 0)
        XCTAssertEqual(view.admittedFrame?.revision, original.revision)
        XCTAssertEqual(view.admittedFrame?.readableText, original.readableText)

        let drawn = expectation(description: "new output survives pressure during preparation")
        drawn.assertForOverFulfill = false
        var failure: TerminalRenderError?
        view.onAppearance = { _, _ in drawn.fulfill() }
        view.onFailure = { failure = $0 }
        try model.feed(Data("\r\nOutput after pressure".utf8))
        try view.submit(model.captureFrame(viewportTop: nil), source: view.source)
        // This can race the worker's preparation or the GPU submission. Each
        // owns its exact resource set independently from the cache reference.
        NotificationCenter.default.post(name: UIApplication.didReceiveMemoryWarningNotification, object: nil)
        await fulfillment(of: [drawn], timeout: 20)
        XCTAssertNil(failure)
        XCTAssertTrue(view.admittedFrame?.readableText.contains("Output after pressure") == true)
        XCTAssertEqual(view.admittedFrame?.source, original.source)
        XCTAssertEqual(view.admittedFrame?.columns, original.columns)
        XCTAssertEqual(view.admittedFrame?.rows, original.rows)
    }

    func testThermalPolicyStopsIdleBlinkWorkAndResumesWithoutNewOutput() async throws {
        _ = try await render("\u{1b}[5mBlinking output\u{1b}[0m", name: "before-thermal-pressure",
            powerPolicy: .init(thermalState: .nominal, lowPower: false))
        let view = try XCTUnwrap(view), original = try XCTUnwrap(view.admittedFrame)
        let steady = expectation(description: "retained blinking screen is presented visibly")
        steady.assertForOverFulfill = false
        var failure: TerminalRenderError?
        view.onAppearance = { _, _ in steady.fulfill() }
        view.onFailure = { failure = $0 }
        view.applyPowerPolicy(.init(thermalState: .critical, lowPower: false))
        await fulfillment(of: [steady], timeout: 20)
        XCTAssertNil(failure)
        XCTAssertEqual(view.admittedFrame?.revision, original.revision)

        let idle = expectation(description: "no decorative redraw under critical thermal pressure")
        idle.isInverted = true
        view.onAppearance = { _, _ in idle.fulfill() }
        await fulfillment(of: [idle], timeout: 0.8)

        let resumed = expectation(description: "cooling re-presents and then blinks retained output")
        resumed.expectedFulfillmentCount = 2
        resumed.assertForOverFulfill = false
        view.onAppearance = { _, _ in resumed.fulfill() }
        view.applyPowerPolicy(.init(thermalState: .nominal, lowPower: false))
        await fulfillment(of: [resumed], timeout: 20)
        XCTAssertNil(failure)
        XCTAssertEqual(view.admittedFrame?.revision, original.revision)
        XCTAssertEqual(view.admittedFrame?.source, original.source)
    }

    func testKeepDesktopSizeFitsTheWholeRemoteGridWithCaretAndPointerInTheSameCells() async throws {
        var configuration = NativeTerminalRenderConfiguration()
        configuration.fitsRemoteGrid = true
        let (shot, caret) = try await render("\u{1b}[1;31mDesktop grid\u{1b}[0m\u{1b}[60;180H",
            name: "observer-full-desktop-grid", configuration: configuration, columns: 180, rows: 60)
        let view = try XCTUnwrap(view), projection = try XCTUnwrap(view.pointerProjection)
        let rect = try XCTUnwrap(caret?.rect)
        XCTAssertEqual(projection.frame.columns, 180); XCTAssertEqual(projection.frame.rows, 60)
        XCTAssertEqual(view.configuration.fontPointSize, configuration.fontPointSize,
            "Fitting must preserve the person's preferred font for a later interactive session")
        XCTAssertGreaterThan(projection.cellSize.width, 0); XCTAssertGreaterThan(projection.cellSize.height, 0)
        XCTAssertLessThanOrEqual(projection.cellSize.width * 180, view.bounds.width + 0.01)
        XCTAssertLessThanOrEqual(projection.cellSize.height * 60, view.bounds.height + 0.01)
        XCTAssertGreaterThan(rect.minX, 0); XCTAssertGreaterThan(rect.minY, 0)
        XCTAssertLessThanOrEqual(rect.maxX, CGFloat(shot.width) + 0.01)
        XCTAssertLessThanOrEqual(rect.maxY, CGFloat(shot.height) + 0.01)
        XCTAssertEqual(rect.width, projection.cellSize.width, accuracy: 0.01)
        XCTAssertEqual(rect.height, projection.cellSize.height, accuracy: 0.01)
        let cell = try XCTUnwrap(projection.frame.columns == 180 ? caret : nil)
        XCTAssertEqual(cell.rect.minX, projection.cellSize.width * 179, accuracy: 0.01)
        XCTAssertEqual(cell.rect.minY, projection.cellSize.height * 59, accuracy: 0.01)
    }

    func testSplitFitChangesOnlyLocalProjectionAndCanReturnToThePreferredSize() async throws {
        var configuration = NativeTerminalRenderConfiguration()
        configuration.cursorBlink = false
        _ = try await render("Shared grid\u{1b}[60;180H", name: "before-split-fit",
            configuration: configuration, columns: 180, rows: 60)
        let view = try XCTUnwrap(view), original = try XCTUnwrap(view.admittedFrame)
        let size = try XCTUnwrap(view.cellSize)
        let fitted = expectation(description: "the retained frame completed at the companion's fitted scale")
        fitted.assertForOverFulfill = false
        view.onAppearance = { _, _ in fitted.fulfill() }
        try view.setFitsRemoteGrid(true)
        await fulfillment(of: [fitted], timeout: 20)
        let projection = try XCTUnwrap(view.pointerProjection)
        XCTAssertLessThan(projection.cellSize.width, size.width)
        XCTAssertLessThanOrEqual(projection.cellSize.width * 180, view.bounds.width + 0.01)
        XCTAssertEqual(view.admittedFrame?.revision, original.revision)
        XCTAssertEqual(view.configuration.fontRevision, configuration.fontRevision)
        let restored = expectation(description: "focusing again restores the original local scale")
        restored.assertForOverFulfill = false
        view.onAppearance = { _, _ in restored.fulfill() }
        try view.setFitsRemoteGrid(false)
        await fulfillment(of: [restored], timeout: 20)
        XCTAssertEqual(try XCTUnwrap(view.cellSize), size)
        XCTAssertEqual(view.admittedFrame?.source, original.source)
        XCTAssertEqual(view.admittedFrame?.columns, 180); XCTAssertEqual(view.admittedFrame?.rows, 60)
    }

    private func redraw(_ view: NativeTerminalRenderView, name: String,
                        change: () throws -> Void) async throws -> NativeTerminalCaret? {
        let completed = expectation(description: name)
        completed.assertForOverFulfill = false
        var caret: NativeTerminalCaret?, failure: TerminalRenderError?
        view.onCaret = { caret = $0 }
        view.onCaretUnavailable = { caret = nil }
        view.onAppearance = { _, _ in completed.fulfill() }
        view.onFailure = { failure = $0 }
        try change()
        XCTAssertNil(view.pointerProjection, "a transform cannot reuse the previous completed draw")
        await fulfillment(of: [completed], timeout: 20)
        XCTAssertNil(failure)
        return caret
    }

    func testReadableSharedGridPansRevealsAndFitsWithoutResizingTheTerminal() async throws {
        var configuration = NativeTerminalRenderConfiguration()
        configuration.fitsRemoteGrid = true; configuration.cursorBlink = false
        _ = try await render("Upper left\u{1b}[60;180H", name: "shared-grid-before-readable-size",
                             configuration: configuration, columns: 180, rows: 60)
        let view = try XCTUnwrap(view), model = try XCTUnwrap(model)
        let original = try XCTUnwrap(view.admittedFrame), fitted = try XCTUnwrap(view.pointerProjection)
        var proposals: [NativeTerminalViewport] = [], modes: [Bool] = []
        view.onViewportChange = { proposals.append($0) }
        view.onLocalViewportChange = { modes.append($0) }
        let readableCaret = try await redraw(view, name: "readable local view reveals the existing cursor") {
            try view.setLocalViewportEnabled(true)
        }
        var projection = try XCTUnwrap(view.pointerProjection)
        XCTAssertGreaterThan(projection.cellSize.width, fitted.cellSize.width)
        XCTAssertGreaterThan(projection.viewport.offset.columns, 0)
        XCTAssertGreaterThan(projection.viewport.offset.rows, 0)
        let caret = try XCTUnwrap(readableCaret)
        let cursorCell = try XCTUnwrap(projection.viewport.cell(atX: Double(caret.rect.midX), y: Double(caret.rect.midY)))
        XCTAssertEqual(cursorCell.column, 179); XCTAssertEqual(cursorCell.row, 59)

        let hiddenCaret = try await redraw(view, name: "pan to the beginning hides the distant caret") {
            try view.setLocalViewportOffset(.zero)
        }
        XCTAssertNil(hiddenCaret, "an offscreen cursor must not become an editable UIKit anchor")
        projection = try XCTUnwrap(view.pointerProjection)
        XCTAssertEqual(projection.viewport.offset, .zero)
        let reading = NativeTerminalAccessibility(view: view)
        let lines = reading.elements().compactMap { $0 as? UIAccessibilityElement }
        let first = try XCTUnwrap(lines.first { $0.accessibilityLabel == "Upper left" })
        XCTAssertEqual(first.accessibilityFrameInContainerSpace.minY, 0, accuracy: 0.001)
        XCTAssertEqual(first.accessibilityFrameInContainerSpace.height, projection.cellSize.height, accuracy: 0.001)
        let actionNames = Set(lines.first?.accessibilityCustomActions?.map(\.name) ?? [])
        XCTAssertTrue(Set(["Pan left", "Pan right", "Pan up", "Pan down", "Reveal cursor", "Fit entire pane"])
            .isSubset(of: actionNames))
        let revealAction = try XCTUnwrap(lines.first?.accessibilityCustomActions?.first { $0.name == "Reveal cursor" })
        var forwardedReveal = 0
        view.onCursorRevealRequest = { forwardedReveal += 1; return true }
        XCTAssertEqual(revealAction.actionHandler?(revealAction), true)
        XCTAssertEqual(forwardedReveal, 1, "the native owner must restore live output for the accessible reveal action")
        view.onCursorRevealRequest = nil

        _ = try await redraw(view, name: "selection follows the clipped local origin") {
            try view.setLocalViewportOffset(.init(columns: 5))
        }
        projection = try XCTUnwrap(view.pointerProjection)
        let row = try XCTUnwrap(projection.frame.lines.first)
        let selection = TerminalTextSelection(.init(row: row.stableIndex, column: 0),
                                              .init(row: row.stableIndex, column: 8))
        let overlay = NativeTerminalSelectionOverlay(frame: view.bounds)
        overlay.show(selection, frame: projection.frame, cell: projection.cellSize, tint: .blue,
            origin: .init(x: projection.viewport.originX, y: projection.viewport.originY))
        let selectedRect = try XCTUnwrap(overlay.selectionBounds)
        XCTAssertEqual(selectedRect.minX, 0, accuracy: 0.001)
        XCTAssertEqual(selectedRect.width, 4 * projection.cellSize.width, accuracy: 0.001)
        XCTAssertTrue(overlay.startHandle.isHidden, "an offscreen selection end must not impersonate a visible cell")
        XCTAssertFalse(overlay.endHandle.isHidden)

        var revealInvalidations = 0
        view.onProjectionInvalidated = { revealInvalidations += 1 }
        let revealed = try await redraw(view, name: "coalesced reveal restores the existing remote cursor") {
            try view.revealLocalCursor()
            for _ in 0..<32 { try view.revealLocalCursor() }
            XCTAssertEqual(revealInvalidations, 1, "repeated input while awaiting a draw must not restart its generation")
        }
        XCTAssertNotNil(revealed)
        XCTAssertEqual(revealInvalidations, 1)
        view.onProjectionInvalidated = nil
        let movedLines = reading.elements().compactMap { $0 as? UIAccessibilityElement }
        XCTAssertTrue(movedLines.contains { $0 === first }, "panning must not replace captured reading elements")
        XCTAssertEqual(first.accessibilityFrameInContainerSpace, .zero,
                       "offscreen text cannot claim a touch target on different visible output")

        var zoom = view.configuration
        zoom.fontPointSize += 4; zoom.fontRevision += 1
        _ = try await redraw(view, name: "font change preserves and clamps the local anchor") {
            try view.updateConfiguration(zoom)
            try model.setFontRevision(zoom.fontRevision)
            try view.submit(model.captureFrame(viewportTop: nil), source: model.source)
        }
        projection = try XCTUnwrap(view.pointerProjection)
        XCTAssertGreaterThan(projection.cellSize.width, fitted.cellSize.width)
        XCTAssertLessThanOrEqual(projection.viewport.offset.columns, projection.viewport.maximumOffset.columns)
        XCTAssertLessThanOrEqual(projection.viewport.offset.rows, projection.viewport.maximumOffset.rows)

        _ = try await redraw(view, name: "fit restores the entire unchanged desktop grid") {
            try view.setLocalViewportEnabled(false)
        }
        projection = try XCTUnwrap(view.pointerProjection)
        XCTAssertEqual(projection.viewport.offset, .zero)
        XCTAssertLessThanOrEqual(projection.cellSize.width * 180, view.bounds.width + 0.01)
        XCTAssertLessThanOrEqual(projection.cellSize.height * 60, view.bounds.height + 0.01)
        XCTAssertEqual(projection.frame.source, original.source)
        XCTAssertEqual(projection.frame.geometryRevision, original.geometryRevision)
        XCTAssertEqual(projection.frame.columns, 180); XCTAssertEqual(projection.frame.rows, 60)
        XCTAssertTrue(proposals.isEmpty, "fit, readable size, pan, zoom, and reveal cannot propose a PTY resize")
        XCTAssertEqual(modes, [true, false])
    }

    func testCaretVisibilityUsesShaderPixelsAtScaleThreeAndRejectsClippedCells() throws {
        var uniforms = TerminalRenderUniforms()
        uniforms.columns = 80; uniforms.rows = 60
        uniforms.cellSize = (20, 41); uniforms.viewport = (780, 601)
        uniforms.origin = (-820, -1859)
        let bottomRight = try XCTUnwrap(NativeTerminalCaretProjection.rectangle(column: 79, row: 59,
                                                                               uniforms: uniforms, scale: 3))
        XCTAssertEqual(bottomRight.maxX, 260, accuracy: 0.000000001)
        XCTAssertEqual(bottomRight.maxY, CGFloat(601) / 3, accuracy: 0.000000001)
        XCTAssertEqual(bottomRight.width, CGFloat(20) / 3, accuracy: 0.000000001)
        // A fraction of a physical pixel outside is genuinely clipped. It
        // cannot acquire a caret merely to compensate for point-space math.
        uniforms.origin.0 += 0.125
        XCTAssertNil(NativeTerminalCaretProjection.rectangle(column: 79, row: 59, uniforms: uniforms, scale: 3))
        uniforms.origin = (-820, -41)
        let topLeft = try XCTUnwrap(NativeTerminalCaretProjection.rectangle(column: 41, row: 1,
                                                                          uniforms: uniforms, scale: 3))
        XCTAssertEqual(topLeft.origin, .zero)
        uniforms.origin.0 -= 0.125
        XCTAssertNil(NativeTerminalCaretProjection.rectangle(column: 41, row: 1, uniforms: uniforms, scale: 3))
        uniforms.origin = (-820, -41.125)
        XCTAssertNil(NativeTerminalCaretProjection.rectangle(column: 41, row: 1, uniforms: uniforms, scale: 3))
    }

    func testAccessibleOutputHasSeparateLinesAndDoesNotExposeConcealedText() async throws {
        _ = try await render("first line\r\nwide: 界 👩‍💻\r\n\u{1b}[8mprivate\u{1b}[0m\r\n$ ",
                             name: "accessible-terminal-lines")
        let view = try XCTUnwrap(view)
        let reading = NativeTerminalAccessibility(view: view)
        let elements = reading.elements().compactMap { $0 as? UIAccessibilityElement }
        XCTAssertEqual(elements.first?.accessibilityLabel, "Terminal output")
        XCTAssertGreaterThan(elements.count, 3)
        let labels = elements.dropFirst().compactMap(\.accessibilityLabel)
        XCTAssertTrue(labels.contains("first line"))
        XCTAssertTrue(labels.contains("wide: 界 👩‍💻"))
        XCTAssertFalse(labels.joined().contains("private"))
        for element in elements.dropFirst() {
            XCTAssertTrue(element.accessibilityTraits.contains(.staticText))
            XCTAssertFalse(element.accessibilityTraits.contains(.updatesFrequently))
            XCTAssertTrue(view.bounds.contains(element.accessibilityFrameInContainerSpace))
            XCTAssertEqual(element.accessibilityCustomActions?.count, 3)
        }
        // UIKit can retain the old rotor/actions. Their capture path must honor
        // the renderer's admission gate, even when invoked outside its getter.
        view.setSceneActive(false)
        XCTAssertTrue(reading.elements(refresh: true).isEmpty)
        XCTAssertNil(view.accessibilityValue)
        view.setSceneActive(true)
        XCTAssertFalse(reading.elements().isEmpty)
        // A paused reading snapshot owns only text. It can be discarded on
        // scene deactivation without closing the terminal or feeding input.
        reading.discard()
        XCTAssertFalse(try XCTUnwrap(model).captureFrame(viewportTop: nil).isEmpty)
    }

    func testHardwareDragUsesCanonicalEncodingAndReleasesOnSceneLossAfterResize() async throws {
        let coordinator = try TerminalInputCoordinator(), transport = try InertTransport()
        let source = try await coordinator.attach(transport)
        let model = try NativeTerminalModel(source: source, geometry: .init(columns: 40, rows: 12), scrollbackRows: 16)
        self.model = model
        let delivery = RenderFrameDelivery()
        let runtime = TerminalModelRuntime(model: model, coordinator: coordinator, delivery: delivery)
        let stream = try await coordinator.makeStream(sceneID: UUID())
        let focus = try await coordinator.changeFocus(stream, to: source)
        let keyboard = try TerminalKeyboardSession(focus: focus, coordinator: coordinator, encoder: runtime)
        var configuration = NativeTerminalRenderConfiguration(); configuration.cursorBlink = false
        let terminal = try await NativeTerminalView(session: keyboard, bundle: .main,
            configuration: configuration, readOnly: false, drawables: WithheldTerminalDrawables())
        self.view = terminal.renderer
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        let window = try XCTUnwrap(scenes.flatMap(\.windows).first { $0.isKeyWindow } ?? scenes.first?.windows.first)
        terminal.frame = CGRect(x: 0, y: 0, width: min(window.bounds.width, 402), height: 260)
        window.addSubview(terminal); terminal.setSceneActive(true); terminal.layoutIfNeeded()
        defer { terminal.retire(); terminal.removeFromSuperview() }
        terminal.onRemotePointer = { event, cancelled, captured in
            if cancelled { captured.cancelPointer(gesture: event.gestureID); return true }
            do { try captured.pointer(event); return true } catch { return false }
        }
        try await runtime.receive(.init(output: Data("\u{1b}[?1002h\u{1b}[?1006hReady".utf8)), source: source)
        try terminal.submit(try await delivery.latestFrame(), source: source)
        try await waitFor("hardware admission needs an actual completed Metal projection") {
            terminal.renderer.pointerProjection != nil && terminal.input.isEditable
        }
        let projection = try XCTUnwrap(terminal.renderer.pointerProjection)
        let start = CGPoint(x: projection.cellSize.width * 2.5, y: projection.cellSize.height * 1.5)
        let moved = CGPoint(x: projection.cellSize.width * 4.5, y: projection.cellSize.height * 2.5)
        let recognizer = try XCTUnwrap(terminal.gestureRecognizers?.compactMap { $0 as? NativeTerminalPointerRecognizer }.first)
        XCTAssertEqual(recognizer.allowedTouchTypes, [NSNumber(value: UITouch.TouchType.indirectPointer.rawValue)])
        XCTAssertEqual(NativeTerminalPointerRecognizer.button(.primary), .left)
        XCTAssertEqual(NativeTerminalPointerRecognizer.button(.secondary), .right)
        XCTAssertNil(NativeTerminalPointerRecognizer.button([.primary, .secondary]))
        XCTAssertTrue(terminal.handleHardwarePointer(.down, button: .left, point: start))
        XCTAssertTrue(terminal.handleHardwarePointer(.move, button: .left, point: moved))
        XCTAssertTrue(terminal.handleHardwarePointer(.up, button: .left, point: moved))
        await keyboard.waitUntilSettled(); try await drainInput(coordinator, source: source)
        let first = await transport.written()
        XCTAssertEqual(first, Data("\u{1b}[<0;3;2M\u{1b}[<32;5;3M\u{1b}[<0;5;3m".utf8))

        XCTAssertTrue(terminal.handleHardwarePointer(.down, button: .right, point: start))
        await keyboard.waitUntilSettled()
        // The model's old geometry can no longer encode anything; closure must
        // still use the canonical release frozen alongside this exact press.
        try model.resize(.init(columns: 41, rows: 12))
        terminal.setSceneActive(false)
        await keyboard.waitUntilSuspended(); try await drainInput(coordinator, source: source)
        let closed = await transport.written()
        XCTAssertEqual(closed, first + Data("\u{1b}[<2;3;2M\u{1b}[<2;3;2m".utf8))
        XCTAssertFalse(terminal.handleHardwarePointer(.move, button: .right, point: moved))
        XCTAssertFalse(terminal.handleHardwarePointer(.down, button: .left, point: start))
        try await runtime.close()
    }

    func testPointerProjectionRequiresCompletedCurrentGeometryAndActiveScene() async throws {
        _ = try await render("\u{1b}[?1000h\u{1b}[?1006hmouse target\r\n$ ", name: "pointer-terminal-geometry")
        let view = try XCTUnwrap(view), model = try XCTUnwrap(model)
        let original = try XCTUnwrap(view.pointerProjection)
        XCTAssertTrue(original.frame.mouseGrabbed)
        XCTAssertGreaterThan(original.cellSize.width, 0); XCTAssertGreaterThan(original.cellSize.height, 0)
        view.setSceneActive(false)
        XCTAssertNil(view.pointerProjection)
        let resumed = expectation(description: "a new completed draw after scene activation")
        var resumedOnce = false
        view.onCaret = { _ in if !resumedOnce { resumedOnce = true; resumed.fulfill() } }
        view.setSceneActive(true)
        XCTAssertNil(view.pointerProjection, "an old completed draw cannot authorize a resumed gesture")
        await fulfillment(of: [resumed], timeout: 20)
        XCTAssertNotNil(view.pointerProjection)

        try model.resize(.init(columns: UInt32(original.frame.columns + 1), rows: UInt32(original.frame.rows)))
        let admitted = expectation(description: "the replacement grid is admitted before it is drawn")
        let resized = expectation(description: "a completed draw of the replacement grid")
        var admittedOnce = false, resizedOnce = false
        view.onFrameAdmitted = { frame in
            if !admittedOnce, frame.geometryRevision > original.frame.geometryRevision {
                admittedOnce = true
                XCTAssertNil(view.pointerProjection, "admission cannot reuse the old grid's completed draw")
                admitted.fulfill()
            }
        }
        view.onCaret = { _ in
            if !resizedOnce, let projection = view.pointerProjection,
               projection.frame.geometryRevision > original.frame.geometryRevision {
                resizedOnce = true; resized.fulfill()
            }
        }
        try view.submit(model.captureFrame(viewportTop: nil), source: model.source)
        await fulfillment(of: [admitted, resized], timeout: 20)
        let current = try XCTUnwrap(view.pointerProjection)
        XCTAssertGreaterThan(current.frame.geometryRevision, original.frame.geometryRevision)
        XCTAssertEqual(current.frame.columns, original.frame.columns + 1)
        view.retire(); view.setSceneActive(true)
        XCTAssertNil(view.pointerProjection, "retirement cannot reactivate pointer authority")
    }

    /// Summed glyph intensity per pixel column of row 0, cell 0 (cell geometry
    /// from the caret, cursor at row 1 column 0).
    private func firstCellColumnProfile(_ shot: Snapshot, _ caret: NativeTerminalCaret?) throws -> [Int] {
        let cell = try XCTUnwrap(caret?.rect, "the drawn frame must publish its caret")
        let height = Int(cell.height.rounded()), top = Int(cell.minY.rounded()) - height
        let width = Int(cell.width.rounded())
        XCTAssertGreaterThanOrEqual(top, 0)
        return (0..<width).map { x in
            (top..<(top + height)).reduce(0) { total, y in
                let (r, g, b) = shot.pixel(x, y)
                return total + max(0, (r + g + b) / 3 - 40)
            }
        }
    }

    /// U+E0B0 (powerline solid right-pointing triangle) is in the bundled Symbols
    /// Nerd Font Mono, not in Menlo. A filled triangle inks its left edge far more
    /// than its right; the missing-glyph box Menlo would draw is a symmetric
    /// outline. The same render with fallbacks disabled is the negative control.
    func testNerdFontSymbolsComeFromTheBundledFallback() async throws {
        let (shot, caret) = try await render("\u{e0b0}\r\n", name: "nerd-font-fallback")
        let profile = try firstCellColumnProfile(shot, caret)
        let inked = profile.indices.filter { profile[$0] > 100 }
        let left = try XCTUnwrap(inked.first), right = try XCTUnwrap(inked.last)
        XCTAssertGreaterThan(profile[left] + profile[left + 1], 3 * (profile[right] + profile[right - 1]),
                             "U+E0B0 must be the filled powerline triangle (profile \(profile))")

        var noFallback = NativeTerminalRenderConfiguration(); noFallback.fallbackFontNames = []
        let (control, controlCaret) = try await render("\u{e0b0}\r\n", name: "nerd-font-no-fallback", configuration: noFallback)
        let boxed = try firstCellColumnProfile(control, controlCaret)
        let boxInk = boxed.indices.filter { boxed[$0] > 100 }
        if let l = boxInk.first, let r = boxInk.last, r > l {
            XCTAssertLessThan(boxed[l] + boxed[l + 1], 3 * (boxed[r] + boxed[r - 1]),
                              "without the fallback the glyph must not look like the triangle (profile \(boxed))")
        }
    }

    /// A glyph's atlas bitmap must keep its own top at the top. "T" has a wide
    /// bar at the top of its ink and a narrow stem below, so an inverted atlas
    /// upload (the first iOS render drew every glyph upside down) puts the wide
    /// rows at the bottom. A symmetric-ink glyph such as a solid half block
    /// cannot detect this: glyph placement comes from the font's ink bounds,
    /// so flipping a solid rectangle changes nothing (verified with a planted
    /// flip, which a U+2580 check let pass).
    func testGlyphsAreDrawnUprightInTheirCells() async throws {
        let (shot, caret) = try await render(String(repeating: "T", count: 8) + "\r\n", name: "glyph-orientation")
        let cell = try XCTUnwrap(caret?.rect, "the drawn frame must publish its caret (cursor at row 1, column 0)")
        let cellHeight = Int(cell.height.rounded()), rowTop = Int(cell.minY.rounded()) - cellHeight
        XCTAssertGreaterThanOrEqual(rowTop, 0)
        XCTAssertGreaterThan(cellHeight, 4)
        let columns = min(shot.width, Int((cell.width * 8).rounded()))
        // Summed glyph intensity per scanline across the eight glyphs of row 0.
        // Intensity, not a light/dark threshold: an antialiased bar can straddle
        // two scanlines at half intensity each.
        let profile = (rowTop..<(rowTop + cellHeight)).map { y in
            (0..<columns).reduce(0) { total, x in
                let (r, g, b) = shot.pixel(x, y)
                return total + max(0, (r + g + b) / 3 - 40)
            }
        }
        let inked = profile.indices.filter { profile[$0] > 300 }
        let first = try XCTUnwrap(inked.first), last = try XCTUnwrap(inked.last)
        XCTAssertGreaterThan(last - first, 3, "the glyphs must span several scanlines")
        let top = profile[first] + profile[first + 1], bottom = profile[last] + profile[last - 1]
        XCTAssertGreaterThan(top, 2 * bottom, "a T's bar must be at the top of its ink, not the bottom (profile \(profile))")
    }

    func testEditMenuOffersPasteWithAndWithoutSelection() async throws {
        let coordinator = try TerminalInputCoordinator()
        let transport = try InertTransport()
        let source = try await coordinator.attach(transport)
        let model = try NativeTerminalModel(source: source, geometry: .init(columns: 40, rows: 12), scrollbackRows: 16)
        self.model = model
        let delivery = RenderFrameDelivery()
        let runtime = TerminalModelRuntime(model: model, coordinator: coordinator, delivery: delivery)
        let stream = try await coordinator.makeStream(sceneID: UUID())
        let focus = try await coordinator.changeFocus(stream, to: source)
        let keyboard = try TerminalKeyboardSession(focus: focus, coordinator: coordinator, encoder: runtime)
        let pasteboard = UIPasteboard.withUniqueName()
        pasteboard.string = "echo pasted"
        var configuration = NativeTerminalRenderConfiguration()
        configuration.cursorBlink = false
        let terminal = try await NativeTerminalView(session: keyboard, bundle: .main,
            configuration: configuration, readOnly: false, drawables: NativeTerminalDrawables(),
            pasteboard: pasteboard)
        self.view = terminal.renderer
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        let window = try XCTUnwrap(scenes.flatMap(\.windows).first { $0.isKeyWindow } ?? scenes.first?.windows.first)
        terminal.frame = CGRect(x: 0, y: 0, width: min(window.bounds.width, 402), height: 260)
        window.addSubview(terminal)
        terminal.setSceneActive(true)
        terminal.layoutIfNeeded()
        defer { terminal.retire(); terminal.removeFromSuperview() }

        var offered: [TerminalPasteReview] = []
        terminal.onPasteReview = { offered.append($0) }
        try await runtime.receive(.init(output: Data("Ready\r\n".utf8)), source: source)
        try terminal.submit(try await delivery.latestFrame(), source: source)
        try await waitFor("rendered frame must enable input") { terminal.input.isEditable }

        let interaction = UIEditMenuInteraction(delegate: terminal)
        let config = UIEditMenuConfiguration(identifier: nil, sourcePoint: CGPoint(x: 40, y: 40))
        let systemPaste = UICommand(title: "Paste", action: #selector(UIResponderStandardEditActions.paste(_:)))
        let suggested = [UIMenu(title: "", options: .displayInline, children: [systemPaste])]

        // Without selection: Paste + Select All, no Copy.
        XCTAssertNil(terminal.selection)
        XCTAssertFalse(terminal.canPerformAction(#selector(UIResponderStandardEditActions.copy(_:)), withSender: nil))
        XCTAssertTrue(terminal.canPerformAction(#selector(UIResponderStandardEditActions.paste(_:)), withSender: nil))
        XCTAssertTrue(terminal.canPerformAction(#selector(UIResponderStandardEditActions.selectAll(_:)), withSender: nil))

        let emptySelectionMenu = try XCTUnwrap(
            terminal.editMenuInteraction(interaction, menuFor: config, suggestedActions: suggested))
        XCTAssertFalse(emptySelectionMenu.children.contains { ($0 as? UIAction)?.title == "Copy" })
        XCTAssertTrue(emptySelectionMenu.children.contains { ($0 as? UICommand) === systemPaste })
        XCTAssertTrue(emptySelectionMenu.children.contains { ($0 as? UIAction)?.title == "Select All" })

        let fallbackMenu = try XCTUnwrap(
            terminal.editMenuInteraction(interaction, menuFor: config, suggestedActions: []))
        XCTAssertTrue(fallbackMenu.children.contains { ($0 as? UIAction)?.title == "Paste" })

        // With selection: Copy + system Paste + Select All.
        terminal.selectScreen()
        XCTAssertNotNil(terminal.selection)
        XCTAssertTrue(terminal.canPerformAction(#selector(UIResponderStandardEditActions.copy(_:)), withSender: nil))
        let selectedMenu = try XCTUnwrap(
            terminal.editMenuInteraction(interaction, menuFor: config, suggestedActions: suggested))
        XCTAssertTrue(selectedMenu.children.contains { ($0 as? UIAction)?.title == "Copy" })
        XCTAssertTrue(selectedMenu.children.contains { ($0 as? UICommand) === systemPaste })
        XCTAssertTrue(selectedMenu.children.contains { ($0 as? UIAction)?.title == "Select All" })

        // Invoking paste clears selection and routes through review.
        terminal.paste(nil)
        XCTAssertNil(terminal.selection)
        XCTAssertEqual(offered.map(\.text), ["echo pasted"])

        terminal.retire()
        XCTAssertFalse(terminal.canPerformAction(#selector(UIResponderStandardEditActions.paste(_:)), withSender: nil))
        XCTAssertNil(terminal.editMenuInteraction(interaction, menuFor: config, suggestedActions: suggested))
    }
}
