import Foundation
import XCTest
@testable import FrankenTermKit

private actor KeyboardTestTransport: TerminalByteTransport {
    nonisolated let identity: TerminalConnectionIdentity
    var output = Data()
    init(machine: String) throws {
        identity = try .init(workspaceID: "work", machineID: machine, routeID: "route", routeRevision: 1,
                             transportID: UUID(), channelID: UUID())
    }
    func writeSome(_ bytes: Data) async throws -> TerminalTransportWrite {
        let count = min(3, bytes.count); output += bytes.prefix(count); return .accepted(count)
    }
    func close() async {}
    func bytes() -> Data { output }
}

/// Deliberately synthetic key encoder. Production must use the canonical Rust
/// mode/keyboard implementation; these tokens expose duplication and ordering.
private actor KeyboardTestEncoder: TerminalKeyboardTransactions, TerminalPointerEncoding {
    var transactionsClosed = false
    func closeTransactions() { transactionsClosed = true }
    func withInputTransaction<Value: Sendable>(source: TerminalSource,
        operation: @Sendable () async throws -> Value) async throws -> Value {
        guard !transactionsClosed else { throw TerminalModelError.closed }
        return try await operation()
    }
    var shouldBlock = false, failNext = false, entered = false
    var continuation: CheckedContinuation<Void, Never>?
    var calls = 0
    var pointerGeometry: UInt64 = 1
    var pointerMotionEnabled = true, pointerReportingEnabled = true
    func setPointerModes(motion: Bool, reporting: Bool = true) {
        pointerMotionEnabled = motion; pointerReportingEnabled = reporting
    }
    func resizePointerGeometry(_ value: UInt64) { pointerGeometry = value }
    func block() { entered = false; shouldBlock = true }
    func fail() { failNext = true }
    func isEntered() -> Bool { entered }
    func release() { shouldBlock = false; continuation?.resume(); continuation = nil }
    func count() -> Int { calls }
    func encode(_ intent: TerminalKeyboardIntent, source: TerminalSource, maximumBytes: Int) async throws -> Data {
        calls += 1; entered = true
        if shouldBlock { await withCheckedContinuation { continuation = $0 } }
        try Task.checkCancellation()
        if failNext { failNext = false; throw TerminalKeyboardError.encoding }
        let bytes: Data
        switch intent {
        case .text(let text): bytes = Data(text.utf8)
        case .key(let key, let phase):
            let prefix: String
            switch phase { case .down: prefix = "D"; case .up: prefix = "U"; case .repeated: prefix = "R"; case .press: prefix = "P" }
            bytes = Data("<\(prefix):\(key.usage)>".utf8)
        case .releaseAll(let keys): bytes = Data(keys.map { "<U:\($0.usage)>" }.joined().utf8)
        }
        guard bytes.count <= maximumBytes else { throw TerminalKeyboardError.capacity }
        return bytes
    }
    func encodePointer(_ event: TerminalPointerEvent, source: TerminalSource, maximumBytes: Int) async throws -> Data {
        calls += 1; entered = true
        if shouldBlock { await withCheckedContinuation { continuation = $0 } }
        try Task.checkCancellation()
        guard event.source == source else { throw TerminalInputError.stale }
        guard event.geometryRevision == pointerGeometry else { throw TerminalModelError.stale }
        let bytes: Data
        switch event.action {
        case .button(let phase, let button, _):
            bytes = !pointerReportingEnabled || (phase == .move && !pointerMotionEnabled)
                ? Data() : Data("<\(phase.rawValue):\(button.rawValue):\(event.column),\(event.row)>".utf8)
        case .click, .wheel:
            bytes = Data("<down><up>".utf8)
        }
        guard bytes.count <= maximumBytes else { throw TerminalKeyboardError.capacity }
        return bytes
    }
}

final class TerminalMarkedTextTests: XCTestCase {
    func testUTF16SelectionRejectsHalfSurrogateAndOverflowWithoutMutation() throws {
        var doc = try TerminalMarkedText()
        try doc.mark("A🦀B", selectedRange: NSRange(location: 3, length: 0))
        for range in [NSRange(location: 2, length: 0), NSRange(location: 1, length: 1),
                      NSRange(location: -1, length: 0), NSRange(location: 0, length: -1),
                      NSRange(location: Int.max, length: 1), NSRange(location: 1, length: Int.max)] {
            XCTAssertThrowsError(try doc.select(range))
            XCTAssertEqual(doc.selection, NSRange(location: 3, length: 0))
        }
        XCTAssertEqual(try doc.substring(NSRange(location: 1, length: 2)), "🦀")
        try doc.replace(NSRange(location: 1, length: 2), with: "界")
        XCTAssertEqual(doc.text, "A界B")
        XCTAssertEqual(doc.selection.location, 2)
    }
    func testBackspaceRemovesWholeCombiningZWJAndFlagClusters() throws {
        for cluster in ["e\u{301}", "👩‍👩‍👧‍👧", "🇺🇸", "👍🏽", "क्‍ष"] {
            var doc = try TerminalMarkedText()
            try doc.mark("prefix" + cluster, selectedRange: NSRange(location: ("prefix" + cluster).utf16.count, length: 0))
            try doc.deleteBackward()
            XCTAssertEqual(doc.text, "prefix", cluster)
            XCTAssertEqual(doc.selection.location, 6)
        }
    }
    func testEmptyMarkedBackspaceDoesNotBecomeRemoteBackspace() throws {
        var doc = try TerminalMarkedText()
        try doc.mark("", selectedRange: NSRange(location: 0, length: 0))
        try doc.deleteBackward()
        XCTAssertTrue(doc.isMarked)
        XCTAssertEqual(doc.text, "")
        doc.clear(); XCTAssertFalse(doc.isMarked)
    }
    func testCompositionReplacementIsAtomicAndByteBounded() throws {
        var doc = try TerminalMarkedText(maximumUTF8Bytes: 8)
        try doc.mark("🦀🦀", selectedRange: NSRange(location: 4, length: 0))
        XCTAssertThrowsError(try doc.mark("🦀🦀x", selectedRange: NSRange(location: 0, length: 0)))
        XCTAssertThrowsError(try doc.replace(NSRange(location: 0, length: 0), with: "x"))
        XCTAssertEqual(doc.text, "🦀🦀")
        try doc.replace(NSRange(location: 0, length: 2), with: "ab")
        XCTAssertEqual(doc.text, "ab🦀")
        XCTAssertEqual(doc.selection.location, 2)
        XCTAssertFalse(String(reflecting: doc).contains("🦀"))
    }
    func testScalarBoundariesInsideCombiningTextAreValidForIME() throws {
        var doc = try TerminalMarkedText()
        try doc.mark("e\u{301}", selectedRange: NSRange(location: 1, length: 0))
        XCTAssertEqual(try doc.substring(NSRange(location: 1, length: 1)), "\u{301}")
        try doc.deleteBackward()
        XCTAssertEqual(doc.text, "")
    }
    func testSelectedRangeReplacementAndDeletionPreserveSurroundingText() throws {
        var doc = try TerminalMarkedText()
        try doc.mark("abc界def", selectedRange: NSRange(location: 2, length: 3))
        try doc.deleteBackward(); XCTAssertEqual(doc.text, "abef")
        try doc.replace(NSRange(location: 1, length: 2), with: "語")
        XCTAssertEqual(doc.text, "a語f")
    }
}

@MainActor
final class TerminalKeyboardSessionTests: XCTestCase {
    private func pointer(_ source: TerminalSource, geometry: UInt64 = 1,
                         action: TerminalPointerAction = .click, column: Int = 2) throws -> TerminalPointerEvent {
        let frame = TerminalRenderFrame(source: source, sequence: 1, geometryRevision: geometry,
            paletteRevision: 1, fontRevision: 1, revision: 1, rows: 2, columns: 4, viewportFirst: 0, flags: 1 | 64,
            cursor: .init(stableRow: 0, column: 0, shape: 1, width: 1, visible: false),
            lines: (0..<2).map { .init(stableIndex: Int64($0), sequence: 1, cells: []) },
            palette: Array(repeating: .init(0, 0, 0), count: 265), links: [], history: .init(first: 0, live: 0))
        return try .init(action: action, column: column, row: 1, frame: frame)
    }

    private func setup(limits: TerminalInputLimits = TerminalInputLimits(), maximumEvents: Int = 128,
                       maximumBytes: Int = 32_768) async throws
        -> (TerminalInputCoordinator, KeyboardTestTransport, TerminalSource, KeyboardTestEncoder, TerminalKeyboardSession) {
        let coordinator = try TerminalInputCoordinator(limits: limits)
        let transport = try KeyboardTestTransport(machine: "build")
        let source = try await coordinator.attach(transport)
        let empty = try await coordinator.makeStream(sceneID: UUID())
        let focus = try await coordinator.changeFocus(empty, to: source)
        let encoder = KeyboardTestEncoder()
        return (coordinator, transport, source, encoder,
                try TerminalKeyboardSession(focus: focus, coordinator: coordinator, encoder: encoder,
                                             maximumEvents: maximumEvents, maximumBytes: maximumBytes))
    }
    private func drain(_ coordinator: TerminalInputCoordinator, _ source: TerminalSource) async throws {
        for _ in 0..<10_000 {
            if try await coordinator.drainOne(source) == .idle { return }
        }
        XCTFail("bounded synthetic transport did not drain")
    }
    private func entered(_ encoder: KeyboardTestEncoder) async {
        for _ in 0..<10_000 {
            if await encoder.isEntered() { return }; await Task.yield()
        }
        XCTFail("controlled encoder did not enter")
    }

    func testEarlierCompositionOrStaleClickCannotOrphanAQueuedDrag() async throws {
        for composing in [true, false] {
            let (coordinator, transport, source, _, session) = try await setup()
            if composing {
                try session.setMarkedText("漢", selectedRange: NSRange(location: 1, length: 0))
                try session.unmarkText()
            } else {
                try session.pointer(pointer(source, geometry: 2))
            }
            let gesture = UUID()
            try session.pointer(pointer(source, action: .button(.down, .left, gesture: gesture)))
            await session.waitUntilSettled()
            XCTAssertNoThrow(try session.pointer(pointer(source, action: .button(.up, .left, gesture: gesture))))
            await session.waitUntilSettled()
            try await drain(coordinator, source)
            let bytes = await transport.bytes()
            XCTAssertEqual(bytes, Data(((composing ? "漢" : "") + "<2:0:2,1><4:0:2,1>").utf8))
            let usage = await coordinator.accounting()
            XCTAssertEqual(usage.cleanupReservationBytes, 0)
            session.suspend(); await session.waitUntilSuspended()
        }
    }

    func testRetryOfFailedTextCannotReplayAnUnadmittedDragAfterButtonUp() async throws {
        let (coordinator, transport, source, encoder, session) = try await setup()
        await encoder.fail()
        let gesture = UUID()
        try session.insertText("before")
        try session.pointer(pointer(source, action: .button(.down, .left, gesture: gesture)))
        try session.insertText("after")
        await session.waitUntilSettled()
        XCTAssertEqual(session.phase, .blocked)
        XCTAssertThrowsError(try session.pointer(pointer(source, action: .button(.up, .left, gesture: gesture))))
        try session.retryLocalAdmission()
        await session.waitUntilSettled()
        try await drain(coordinator, source)
        let bytes = await transport.bytes()
        XCTAssertEqual(bytes, Data("beforeafter".utf8))
        let usage = await coordinator.accounting()
        XCTAssertEqual(usage.cleanupReservationBytes, 0)
        XCTAssertEqual(session.accounting.discardedUnadmittedEvents, 1)
        session.suspend(); await session.waitUntilSuspended()
    }

    func testCancellingInFlightButtonUpReusesItsSlotAndFrozenEndpoint() async throws {
        let (coordinator, transport, source, encoder, session) = try await setup(maximumEvents: 2)
        let gesture = UUID()
        try session.pointer(pointer(source, action: .button(.down, .left, gesture: gesture)))
        await session.waitUntilSettled()
        await encoder.block()
        try session.pointer(pointer(source, action: .button(.up, .left, gesture: gesture), column: 3))
        await entered(encoder)
        try session.insertText("after")
        session.cancelPointer(gesture: gesture)
        XCTAssertEqual(session.accounting.pendingEvents, 2)
        await encoder.release()
        await session.waitUntilSettled()
        try await drain(coordinator, source)
        let bytes = await transport.bytes()
        XCTAssertEqual(bytes, Data("<2:0:2,1><4:0:2,1>after".utf8))
        let usage = await coordinator.accounting()
        XCTAssertEqual(usage.cleanupReservationBytes, 0)
        session.suspend(); await session.waitUntilSuspended()
    }

    func testHardwareDragCoalescesMovementAndReservesItsFinalLocalSlot() async throws {
        let (coordinator, transport, source, _, session) = try await setup(maximumEvents: 3, maximumBytes: 96)
        let gesture = UUID()
        try session.pointer(pointer(source, action: .button(.down, .left, gesture: gesture)))
        for column in 0..<1000 {
            try session.pointer(pointer(source, action: .button(.move, .left, gesture: gesture), column: column % 4))
        }
        XCTAssertEqual(session.accounting.pendingEvents, 2)
        XCTAssertThrowsError(try session.insertText("full"))
        try session.pointer(pointer(source, action: .button(.up, .left, gesture: gesture), column: 3))
        XCTAssertEqual(session.accounting.pendingEvents, 3)
        await session.waitUntilSettled(); try await drain(coordinator, source)
        let bytes = await transport.bytes()
        XCTAssertEqual(bytes, Data("<2:0:2,1><3:0:3,1><4:0:3,1>".utf8))
        XCTAssertEqual(session.phase, .active)
        session.suspend(); await session.waitUntilSuspended()
    }

    func testQuickHardwareClickIsNotDiscardedAndWrongButtonCannotReplaceCleanup() async throws {
        let (coordinator, transport, source, _, session) = try await setup()
        let gesture = UUID()
        try session.pointer(pointer(source, action: .button(.down, .left, gesture: gesture)))
        XCTAssertThrowsError(try session.pointer(pointer(source)))
        XCTAssertThrowsError(try session.pointer(pointer(source, action: .button(.move, .right, gesture: gesture))))
        XCTAssertThrowsError(try session.pointer(pointer(source, action: .button(.up, .right, gesture: gesture))))
        try session.pointer(pointer(source, action: .button(.up, .left, gesture: gesture)))
        await session.waitUntilSettled(); try await drain(coordinator, source)
        let bytes = await transport.bytes()
        XCTAssertEqual(bytes, Data("<2:0:2,1><4:0:2,1>".utf8))
        session.suspend(); await session.waitUntilSuspended()
    }

    func testClickOnlyReportingUpdatesReleaseEndpointAndDisabledReportingKeepsFrozenCleanup() async throws {
        let (coordinator, transport, source, encoder, session) = try await setup()
        await encoder.setPointerModes(motion: false)
        let first = UUID()
        try session.pointer(pointer(source, action: .button(.down, .left, gesture: first)))
        try session.pointer(pointer(source, action: .button(.move, .left, gesture: first), column: 3))
        await session.waitUntilSettled()
        session.cancelPointer(gesture: first)
        await session.waitUntilSettled()
        let second = UUID()
        try session.pointer(pointer(source, action: .button(.down, .left, gesture: second)))
        await session.waitUntilSettled()
        // Physical Up owns its final point even if UIKit omitted a last Move.
        try session.pointer(pointer(source, action: .button(.up, .left, gesture: second), column: 1))
        await session.waitUntilSettled()
        let third = UUID()
        try session.pointer(pointer(source, action: .button(.down, .left, gesture: third)))
        await session.waitUntilSettled()
        await encoder.setPointerModes(motion: false, reporting: false)
        try session.pointer(pointer(source, action: .button(.move, .left, gesture: third), column: 0))
        try session.pointer(pointer(source, action: .button(.up, .left, gesture: third), column: 0))
        await session.waitUntilSettled(); try await drain(coordinator, source)
        let bytes = await transport.bytes()
        XCTAssertEqual(bytes, Data("<2:0:2,1><4:0:3,1><2:0:2,1><4:0:1,1><2:0:2,1><4:0:2,1>".utf8))
        session.suspend(); await session.waitUntilSuspended()
    }

    func testCancelledPressEncodingCannotAdmitAfterProjectionLoss() async throws {
        let (coordinator, transport, source, encoder, session) = try await setup()
        let gesture = UUID()
        await encoder.block()
        try session.pointer(pointer(source, action: .button(.down, .left, gesture: gesture)))
        await entered(encoder)
        session.cancelPointer(gesture: gesture)
        await encoder.release()
        await session.waitUntilSettled(); try await drain(coordinator, source)
        let bytes = await transport.bytes()
        XCTAssertTrue(bytes.isEmpty)
        let accounting = await coordinator.accounting()
        XCTAssertEqual(accounting.cleanupReservationBytes, 0)
        XCTAssertEqual(session.phase, .active)
        session.suspend(); await session.waitUntilSuspended()
    }

    func testStaleMotionReleasesOriginalButtonAndLaterTypingContinues() async throws {
        let (coordinator, transport, source, encoder, session) = try await setup()
        let gesture = UUID()
        try session.pointer(pointer(source, action: .button(.down, .middle, gesture: gesture)))
        await session.waitUntilSettled()
        await encoder.resizePointerGeometry(2)
        try session.pointer(pointer(source, action: .button(.move, .middle, gesture: gesture), column: 3))
        try session.insertText("after")
        await session.waitUntilSettled(); try await drain(coordinator, source)
        let bytes = await transport.bytes()
        XCTAssertEqual(bytes, Data("<2:1:2,1><4:1:2,1>after".utf8))
        XCTAssertEqual(session.phase, .active)
        session.suspend(); await session.waitUntilSuspended()
    }

    func testHardwareGestureCannotRebindToNewGeometryOrReleaseANewerGesture() async throws {
        let (coordinator, transport, source, encoder, session) = try await setup()
        let old = UUID()
        try session.pointer(pointer(source, action: .button(.down, .left, gesture: old)))
        await session.waitUntilSettled()
        await encoder.resizePointerGeometry(2)
        XCTAssertThrowsError(try session.pointer(pointer(source, geometry: 2,
            action: .button(.move, .left, gesture: old), column: 3)))
        await session.waitUntilSettled()
        let next = UUID()
        try session.pointer(pointer(source, geometry: 2, action: .button(.down, .left, gesture: next)))
        await session.waitUntilSettled()
        XCTAssertThrowsError(try session.pointer(pointer(source, geometry: 2, action: .button(.up, .left, gesture: old))))
        session.cancelPointer(gesture: old)
        try session.pointer(pointer(source, geometry: 2, action: .button(.up, .left, gesture: next)))
        await session.waitUntilSettled(); try await drain(coordinator, source)
        let bytes = await transport.bytes()
        XCTAssertEqual(bytes, Data("<2:0:2,1><4:0:2,1><2:0:2,1><4:0:2,1>".utf8))
        session.suspend(); await session.waitUntilSuspended()
    }

    func testSuspensionReleasesFrozenButtonEvenWhenModelTransactionsAreClosed() async throws {
        let (coordinator, transport, source, encoder, session) = try await setup()
        let gesture = UUID()
        try session.pointer(pointer(source, action: .button(.down, .right, gesture: gesture)))
        await session.waitUntilSettled()
        await encoder.closeTransactions()
        session.suspend(); await session.waitUntilSuspended()
        try await drain(coordinator, source)
        let bytes = await transport.bytes()
        XCTAssertEqual(bytes, Data("<2:2:2,1><4:2:2,1>".utf8))
        XCTAssertEqual(session.phase, .retired)
        let accounting = await coordinator.accounting()
        XCTAssertEqual(accounting.cleanupReservationBytes, 0)
    }

    func testPointerUsesKeyboardFIFOAndRejectsForeignSourceAndComposition() async throws {
        let (coordinator, transport, source, _, session) = try await setup()
        let other = try await coordinator.attach(KeyboardTestTransport(machine: "other"))
        XCTAssertThrowsError(try session.pointer(pointer(other))) {
            XCTAssertEqual($0 as? TerminalInputError, .stale)
        }
        try session.insertText("before")
        try session.pointer(pointer(source))
        try session.insertText("after")
        await session.waitUntilSettled(); try await drain(coordinator, source)
        let written = await transport.bytes()
        XCTAssertEqual(written, Data("before<down><up>after".utf8))
        XCTAssertEqual(session.accounting.admittedEvents, 3)
        try session.setMarkedText("draft", selectedRange: NSRange(location: 5, length: 0))
        XCTAssertThrowsError(try session.pointer(pointer(source))) {
            XCTAssertEqual($0 as? TerminalInputError, .compositionPending)
        }
        session.suspend(); await session.waitUntilSuspended()
    }

    func testPointerCapacityRefusesWholeClickAndExplicitRetryAdmitsItOnce() async throws {
        var limits = TerminalInputLimits(); limits.bytesPerConnection = 16; limits.totalBytes = 64
        let (coordinator, transport, source, _, session) = try await setup(limits: limits)
        try session.insertText("12345678")
        try session.pointer(pointer(source))
        await session.waitUntilSettled()
        XCTAssertEqual(session.phase, .blocked)
        XCTAssertEqual(session.accounting.admittedEvents, 1)
        let queued = await coordinator.accounting()
        XCTAssertEqual(queued.retainedBytes, 8, "neither mouse transition fits by itself")
        try await drain(coordinator, source)
        let beforeRetry = await transport.bytes()
        XCTAssertEqual(beforeRetry, Data("12345678".utf8))
        try session.retryLocalAdmission()
        await session.waitUntilSettled(); try await drain(coordinator, source)
        let afterRetry = await transport.bytes()
        XCTAssertEqual(afterRetry, Data("12345678<down><up>".utf8))
        XCTAssertEqual(session.phase, .active)
        session.suspend(); await session.waitUntilSuspended()
    }

    func testStalePointerGeometryIsDiscardedWithoutBlockingLaterTyping() async throws {
        let (coordinator, transport, source, encoder, session) = try await setup()
        await encoder.resizePointerGeometry(2)
        try session.pointer(pointer(source, geometry: 1))
        try session.insertText("still typing")
        await session.waitUntilSettled(); try await drain(coordinator, source)
        let written = await transport.bytes()
        XCTAssertEqual(written, Data("still typing".utf8))
        XCTAssertEqual(session.phase, .active); XCTAssertNil(session.recovery)
        XCTAssertEqual(session.accounting.discardedUnadmittedEvents, 1)
        session.suspend(); await session.waitUntilSuspended()
    }

    func testAdmittedPointerStaysOnOriginalSourceAcrossFocusHandoff() async throws {
        let (coordinator, transport, source, encoder, session) = try await setup()
        let otherTransport = try KeyboardTestTransport(machine: "other")
        let other = try await coordinator.attach(otherTransport)
        await encoder.block()
        try session.pointer(pointer(source))
        await entered(encoder)
        let handoff = Task { try await session.handoff(to: other) }
        for _ in 0..<100 where session.phase == .active { await Task.yield() }
        await encoder.release()
        let next = try await handoff.value
        XCTAssertEqual(next.source, other)
        try await drain(coordinator, source); try await drain(coordinator, other)
        let original = await transport.bytes(), successor = await otherTransport.bytes()
        XCTAssertEqual(original, Data("<down><up>".utf8)); XCTAssertTrue(successor.isEmpty)
        XCTAssertThrowsError(try session.pointer(pointer(source)))
    }

    func testRealCoordinatorReceivesCommittedTextExactlyOnceWithoutReturn() async throws {
        let (coordinator, transport, source, _, session) = try await setup()
        try session.setMarkedText("候", selectedRange: NSRange(location: 1, length: 0))
        try session.setMarkedText("候補", selectedRange: NSRange(location: 2, length: 0))
        await session.waitUntilSettled()
        try await drain(coordinator, source)
        let before = await transport.bytes(); XCTAssertTrue(before.isEmpty)
        try session.unmarkText(); try session.unmarkText()
        await session.waitUntilSettled(); try await drain(coordinator, source)
        let after = await transport.bytes(); XCTAssertEqual(after, Data("候補".utf8))
        XCTAssertFalse(session.document.isMarked)
        session.suspend(); await session.waitUntilSuspended()
    }
    func testCandidateInsertReplacesMarkedTextAndRepeatedActualTextIsNotDeduplicated() async throws {
        let (coordinator, transport, source, _, session) = try await setup()
        try session.setMarkedText("ni", selectedRange: NSRange(location: 2, length: 0))
        try session.insertText("你")
        try session.insertText("你")
        await session.waitUntilSettled(); try await drain(coordinator, source)
        let bytes = await transport.bytes(); XCTAssertEqual(bytes, Data("你你".utf8))
        session.suspend(); await session.waitUntilSuspended()
    }
    func testMarkedBackspaceNeverLeaksToTerminal() async throws {
        let (coordinator, transport, source, _, session) = try await setup()
        try session.setMarkedText("🦀", selectedRange: NSRange(location: 2, length: 0))
        try session.deleteBackward(); try session.deleteBackward(); try session.unmarkText()
        await session.waitUntilSettled(); try await drain(coordinator, source)
        let before = await transport.bytes(); XCTAssertEqual(before, Data())
        try session.deleteBackward()
        await session.waitUntilSettled(); try await drain(coordinator, source)
        let after = await transport.bytes(); XCTAssertEqual(after, Data("<P:42>".utf8))
        session.suspend(); await session.waitUntilSuspended()
    }
    func testBlockedEncoderCannotRetargetCompositionAcrossHandoff() async throws {
        let (coordinator, transport, source, encoder, session) = try await setup()
        let second = try KeyboardTestTransport(machine: "gpu"), destination = try await coordinator.attach(second)
        await encoder.block()
        try session.setMarkedText("original", selectedRange: NSRange(location: 8, length: 0))
        let switcher = Task { try await session.handoff(to: destination) }
        await entered(encoder)
        XCTAssertFalse(session.acceptsInput)
        XCTAssertThrowsError(try session.insertText("late"))
        await encoder.release()
        let next = try await switcher.value
        XCTAssertEqual(next.source, destination)
        _ = try await coordinator.submit(next, encodedBytes: Data("new".utf8))
        try await drain(coordinator, source); try await drain(coordinator, destination)
        let old = await transport.bytes(), new = await second.bytes()
        XCTAssertEqual(old, Data("original".utf8)); XCTAssertEqual(new, Data("new".utf8))
        XCTAssertThrowsError(try session.insertText("later"))
        session.suspend() // Disposal of old responder cannot revoke its successor.
        _ = try await coordinator.submit(next, encodedBytes: Data("!".utf8))
        _ = try await coordinator.suspend(next)
    }
    func testHandoffCleanupUsesReservedBudgetBehindOriginalKeys() async throws {
        var limits = TerminalInputLimits(); limits.bytesPerConnection = 8; limits.totalBytes = 8
        let (coordinator, transport, source, _, session) = try await setup(limits: limits)
        try session.key(TerminalHardwareKey(usage: 4), phase: .down)
        await session.waitUntilSettled()
        let next = try await session.handoff(to: nil)
        XCTAssertNil(next.source)
        try await drain(coordinator, source)
        let bytes = await transport.bytes(); XCTAssertEqual(bytes, Data("<D:4><U:4>".utf8))
        _ = try await coordinator.suspend(next)
    }
    func testNativeQueueIncludesInFlightPayloadAndCapsBeforeCopy() async throws {
        let (coordinator, transport, source, encoder, session) = try await setup(maximumEvents: 2, maximumBytes: 16)
        await encoder.block(); try session.insertText("12345678"); await entered(encoder)
        try session.insertText("abcdefgh")
        XCTAssertEqual(session.accounting.pendingUTF8Bytes, 16)
        XCTAssertEqual(session.accounting.pendingEvents, 2)
        XCTAssertThrowsError(try session.insertText("x"))
        XCTAssertThrowsError(try session.setMarkedText("x", selectedRange: NSRange(location: 1, length: 0)))
        XCTAssertFalse(session.document.isMarked)
        await encoder.release(); await session.waitUntilSettled(); try await drain(coordinator, source)
        let bytes = await transport.bytes(); XCTAssertEqual(bytes, Data("12345678abcdefgh".utf8))
        session.suspend(); await session.waitUntilSuspended()
    }
    func testLocalFailureStopsSuffixAndExplicitRetryDoesNotDuplicateEarlierText() async throws {
        let (coordinator, transport, source, encoder, session) = try await setup()
        try session.insertText("first"); await session.waitUntilSettled()
        await encoder.fail(); try session.insertText("second"); try session.insertText("third")
        await session.waitUntilSettled()
        XCTAssertEqual(session.phase, .blocked); XCTAssertEqual(session.accounting.pendingEvents, 2)
        try await drain(coordinator, source)
        let before = await transport.bytes(); XCTAssertEqual(before, Data("first".utf8))
        try session.retryLocalAdmission(); await session.waitUntilSettled(); try await drain(coordinator, source)
        let after = await transport.bytes(); XCTAssertEqual(after, Data("firstsecondthird".utf8))
        session.suspend(); await session.waitUntilSuspended()
    }
    func testSuspensionDropsUnadmittedEncoderResultAndRetiresFocus() async throws {
        let (coordinator, transport, source, encoder, session) = try await setup()
        await encoder.block(); try session.insertText("secret"); await entered(encoder)
        try session.insertText("later"); session.suspend()
        XCTAssertEqual(session.phase, .suspending)
        XCTAssertThrowsError(try session.insertText("very late"))
        await encoder.release(); await session.waitUntilSuspended(); try await drain(coordinator, source)
        let bytes = await transport.bytes(); XCTAssertTrue(bytes.isEmpty)
        XCTAssertEqual(session.phase, .retired); XCTAssertEqual(session.accounting.pendingUTF8Bytes, 0)
        XCTAssertEqual(session.accounting.discardedUnadmittedEvents, 2)
        do { _ = try await coordinator.submit(session.originalFocus, encodedBytes: Data([1])); XCTFail("retired focus accepted") }
        catch let error as TerminalInputError { XCTAssertEqual(error, .stale) }
    }
    func testSuspensionDuringHandoffOwnsAndRetiresTheActualFocus() async throws {
        let (coordinator, _, _, encoder, session) = try await setup()
        let other = try KeyboardTestTransport(machine: "other"), source = try await coordinator.attach(other)
        await encoder.block()
        try session.insertText("pending")
        let switcher = Task { try await session.handoff(to: source) }
        await entered(encoder); session.suspend(); await encoder.release()
        do { _ = try await switcher.value; XCTFail("suspended handoff succeeded") } catch { }
        await session.waitUntilSuspended()
        let accounting = await coordinator.accounting(); XCTAssertEqual(accounting.streams, 0)
        XCTAssertEqual(session.phase, .retired)
    }
    func testRealCoordinatorCapacityFailureRetainsCompositionForRetry() async throws {
        var limits = TerminalInputLimits(); limits.bytesPerConnection = 16; limits.totalBytes = 16
        let (coordinator, transport, source, _, session) = try await setup(limits: limits)
        try session.insertText("1234567890123456"); await session.waitUntilSettled()
        try session.setMarkedText("候補", selectedRange: NSRange(location: 2, length: 0))
        try session.unmarkText(); await session.waitUntilSettled()
        XCTAssertEqual(session.phase, .blocked)
        try await drain(coordinator, source)
        try session.retryLocalAdmission(); await session.waitUntilSettled(); try await drain(coordinator, source)
        let bytes = await transport.bytes(); XCTAssertEqual(bytes, Data("1234567890123456候補".utf8))
        session.suspend(); await session.waitUntilSuspended()
    }
    func testCancelledNavigationDoesNotMoveFocusOrReplayInput() async throws {
        let (coordinator, transport, source, encoder, session) = try await setup()
        let other = try KeyboardTestTransport(machine: "other"), destination = try await coordinator.attach(other)
        await encoder.block(); try session.insertText("original")
        let switcher = Task { try await session.handoff(to: destination) }
        await entered(encoder); switcher.cancel(); await encoder.release()
        do { _ = try await switcher.value; XCTFail("cancelled navigation succeeded") } catch { }
        XCTAssertEqual(session.phase, .active)
        try session.insertText("stayed"); await session.waitUntilSettled()
        try await drain(coordinator, source); try await drain(coordinator, destination)
        let old = await transport.bytes(), new = await other.bytes()
        XCTAssertEqual(old, Data("originalstayed".utf8)); XCTAssertTrue(new.isEmpty)
        session.suspend(); await session.waitUntilSuspended()
    }
    func testOrphanedKeyReleasesAndRepeatsAreIgnoredInFreshContext() async throws {
        let (coordinator, transport, source, encoder, session) = try await setup()
        let key = try TerminalHardwareKey(usage: 4, characters: "a")
        try session.key(key, phase: .up); try session.key(key, phase: .repeated)
        await session.waitUntilSettled()
        let calls = await encoder.count(); XCTAssertEqual(calls, 0)
        try session.key(key, phase: .down); try session.key(key, phase: .repeated); try session.key(key, phase: .up)
        await session.waitUntilSettled(); try await drain(coordinator, source)
        let bytes = await transport.bytes(); XCTAssertEqual(bytes, Data("<D:4><R:4><U:4>".utf8))
        XCTAssertEqual(session.accounting.heldKeys, 0)
        session.suspend(); await session.waitUntilSuspended()
    }
    func testSourceLossRejectsCompositionAndHandoffWithoutNewHostInput() async throws {
        let (coordinator, transport, source, _, session) = try await setup()
        let other = try KeyboardTestTransport(machine: "other"), destination = try await coordinator.attach(other)
        try session.setMarkedText("unsent", selectedRange: NSRange(location: 6, length: 0))
        await session.waitUntilSettled(); try await coordinator.disconnect(source)
        do { _ = try await session.handoff(to: destination); XCTFail("lost source committed") } catch { }
        XCTAssertEqual(session.phase, .blocked)
        XCTAssertEqual(session.accounting.pendingEvents, 1)
        let old = await transport.bytes(), new = await other.bytes()
        XCTAssertTrue(old.isEmpty); XCTAssertTrue(new.isEmpty)
        session.suspend(); await session.waitUntilSuspended()
    }
    func testHeldKeyCountIsBoundedAndSuspensionReleasesAcceptedKeysOnly() async throws {
        let (coordinator, transport, source, _, session) = try await setup()
        for usage in 4..<37 { try session.key(TerminalHardwareKey(usage: UInt16(usage)), phase: .down) }
        await session.waitUntilSettled()
        XCTAssertEqual(session.phase, .blocked); XCTAssertEqual(session.accounting.heldKeys, 32)
        XCTAssertEqual(session.accounting.pendingEvents, 1)
        session.suspend(); await session.waitUntilSuspended(); try await drain(coordinator, source)
        let expected = (4..<36).map { "<D:\($0)>" }.joined() + (4..<36).map { "<U:\($0)>" }.joined()
        let bytes = await transport.bytes(); XCTAssertEqual(bytes, Data(expected.utf8))
    }
}
