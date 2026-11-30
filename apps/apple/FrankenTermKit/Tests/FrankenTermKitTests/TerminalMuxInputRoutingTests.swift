import Foundation
import XCTest
@testable import FrankenTermKit

final class TerminalMuxInputRoutingTests: XCTestCase {
    func testHardwareDragCoalescesOnlyMovementAndCarriesOneNativeGestureToken() throws {
        let routing = TerminalMuxInputRouting()
        try routing.replaceInventory([4])
        let destination = try routing.select(pane: 4); routing.didApplyOutput(destination)
        let gesture = UUID()
        try routing.enqueuePointer(.button(.down, .left, gesture: gesture, column: 1, row: 2, modifiers: [.shift]),
                                   destination: destination)
        for column in 0..<1000 {
            try routing.enqueuePointer(.button(.move, .left, gesture: gesture, column: column % 512, row: 2, modifiers: [.shift]),
                                       destination: destination)
        }
        XCTAssertEqual(routing.pendingPointerCount, 2)
        XCTAssertThrowsError(try routing.enqueuePointer(.click(column: 1, row: 2), destination: destination))
        try routing.enqueuePointer(.button(.up, .left, gesture: gesture, column: 487, row: 2, modifiers: [.shift]),
                                   destination: destination)
        let press = try XCTUnwrap(routing.takePointer()), move = try XCTUnwrap(routing.takePointer())
        let release = try XCTUnwrap(routing.takePointer())
        XCTAssertGreaterThan(press.gestureToken, 0)
        XCTAssertEqual(move.gestureToken, press.gestureToken); XCTAssertEqual(release.gestureToken, press.gestureToken)
        XCTAssertEqual(move.action, .button(.move, .left, gesture: gesture, column: 487, row: 2, modifiers: [.shift]))
        XCTAssertTrue(release.isRelease); XCTAssertFalse(routing.hasPendingPointers)
        let replacement = UUID()
        try routing.enqueuePointer(.button(.down, .left, gesture: replacement, column: 0, row: 0, modifiers: []),
                                   destination: destination)
        XCTAssertGreaterThan(try XCTUnwrap(routing.takePointer()).gestureToken, press.gestureToken)
        XCTAssertThrowsError(try routing.enqueuePointer(.button(.up, .left, gesture: gesture, column: 0, row: 0, modifiers: []),
                                                        destination: destination))
        let cleanup = try XCTUnwrap(routing.takePointerForClose())
        XCTAssertTrue(cleanup.isRelease)
        XCTAssertThrowsError(try routing.enqueuePointer(.button(.down, .left, gesture: UUID(), column: 0, row: 0, modifiers: []),
                                                        destination: destination))
    }

    func testHardwareCleanupSurvivesVisitChangeWithoutRetargetingOrReplayingUnsentMotion() throws {
        let routing = TerminalMuxInputRouting()
        try routing.replaceInventory([4, 5])
        let original = try routing.select(pane: 4); routing.didApplyOutput(original)
        let gesture = UUID()
        try routing.enqueuePointer(.button(.down, .right, gesture: gesture, column: 1, row: 2, modifiers: [.control]),
                                   destination: original)
        let press = try XCTUnwrap(routing.takePointer())
        XCTAssertNil(routing.takePointer(), "an idle queue must retain the admitted button owner")
        try routing.enqueuePointer(.button(.move, .right, gesture: gesture, column: 8, row: 9, modifiers: []),
                                   destination: original)
        let next = try routing.select(pane: 5)
        let cleanup = try XCTUnwrap(routing.takePointer())
        XCTAssertEqual(cleanup.destination, original)
        XCTAssertEqual(cleanup.gestureToken, press.gestureToken)
        XCTAssertEqual(cleanup.action, .button(.up, .right, gesture: gesture, column: 1, row: 2, modifiers: [.control]))
        XCTAssertFalse(routing.current.ready)
        routing.didApplyOutput(next)
        XCTAssertThrowsError(try routing.enqueuePointer(.button(.move, .right, gesture: gesture, column: 3, row: 4, modifiers: []),
                                                        destination: original))
        XCTAssertFalse(routing.hasPendingPointers)
    }

    func testHardwareCancellationDropsUnsentPressAndNeverReleasesReusedPaneNumber() throws {
        let routing = TerminalMuxInputRouting()
        try routing.replaceInventory([4])
        let original = try routing.select(pane: 4); routing.didApplyOutput(original)
        let gesture = UUID()
        try routing.enqueuePointer(.button(.down, .middle, gesture: gesture, column: 1, row: 1, modifiers: []),
                                   destination: original)
        routing.discardPointers()
        XCTAssertNil(routing.takePointer(), "an unsent press needs no synthetic release")
        try routing.enqueuePointer(.button(.down, .middle, gesture: UUID(), column: 1, row: 1, modifiers: []),
                                   destination: original)
        XCTAssertNotNil(routing.takePointer())
        routing.remove(pane: 4)
        try routing.replaceInventory([4])
        let reused = try routing.select(pane: 4); routing.didApplyOutput(reused)
        XCTAssertNil(routing.takePointerForClose(), "cleanup cannot target a reused numeric pane ID")
    }

    func testCancellingAnIdleDispatchedDragWakesCleanupOutsideTheRoutingLock() throws {
        let routing = TerminalMuxInputRouting()
        try routing.replaceInventory([1])
        let destination = try routing.select(pane: 1); routing.didApplyOutput(destination)
        try routing.enqueuePointer(.button(.down, .left, gesture: UUID(), column: 1, row: 1, modifiers: []),
                                   destination: destination)
        let down = try XCTUnwrap(routing.takePointer())
        XCTAssertNil(routing.takePointer())
        let wake = expectation(description: "cleanup wakes idle transport without holding routing lock")
        routing.setPointerWaker {
            XCTAssertTrue(routing.hasPendingPointers)
            wake.fulfill()
        }
        routing.discardPointers()
        wait(for: [wake], timeout: 1)
        let cleanup = try XCTUnwrap(routing.takePointer())
        XCTAssertEqual(cleanup.gestureToken, down.gestureToken); XCTAssertTrue(cleanup.isRelease)
        routing.setPointerWaker(nil)
    }

    func testNativePressRefusalDropsOnlyItsCaptureAndMotionRefusalKeepsItsOriginalRelease() throws {
        let routing = TerminalMuxInputRouting()
        try routing.replaceInventory([1])
        let destination = try routing.select(pane: 1); routing.didApplyOutput(destination)
        let refused = UUID()
        try routing.enqueuePointer(.button(.down, .left, gesture: refused, column: 1, row: 1, modifiers: []),
                                   destination: destination)
        let first = try XCTUnwrap(routing.takePointer())
        try routing.enqueuePointer(.button(.move, .left, gesture: refused, column: 2, row: 2, modifiers: []),
                                   destination: destination)
        try routing.enqueuePointer(.button(.up, .left, gesture: refused, column: 2, row: 2, modifiers: []),
                                   destination: destination)
        routing.rejectedPointer(first)
        XCTAssertFalse(routing.hasPendingPointers, "a known no-effect press needs no synthetic Up")

        let accepted = UUID()
        try routing.enqueuePointer(.button(.down, .right, gesture: accepted, column: 3, row: 3, modifiers: []),
                                   destination: destination)
        let second = try XCTUnwrap(routing.takePointer())
        try routing.enqueuePointer(.button(.move, .right, gesture: accepted, column: 4, row: 4, modifiers: []),
                                   destination: destination)
        let move = try XCTUnwrap(routing.takePointer())
        routing.rejectedPointer(first)
        XCTAssertFalse(routing.hasPendingPointers, "a late old refusal cannot cancel a newer owner")
        routing.rejectedPointer(move)
        let cleanup = try XCTUnwrap(routing.takePointer())
        XCTAssertTrue(cleanup.isRelease); XCTAssertEqual(cleanup.gestureToken, second.gestureToken)
        XCTAssertEqual(cleanup.destination, destination)
        XCTAssertEqual(cleanup.action, .button(.up, .right, gesture: accepted, column: 3, row: 3, modifiers: []))
    }

    func testViewOnlyRoutingRejectsEveryHardwarePhase() throws {
        let routing = TerminalMuxInputRouting(permitsInput: false)
        try routing.replaceInventory([1])
        let destination = try routing.select(pane: 1); routing.didApplyOutput(destination)
        let gesture = UUID()
        for phase in [TerminalPointerPhase.down, .move, .up] {
            XCTAssertThrowsError(try routing.enqueuePointer(.button(phase, .left, gesture: gesture,
                column: 0, row: 0, modifiers: []), destination: destination))
        }
        XCTAssertFalse(routing.hasPendingPointers)
    }

    func testNewVisitWaitsForAppliedOutputAndRoundTripCannotReviveOldAdmission() throws {
        let routing = TerminalMuxInputRouting()
        try routing.replaceInventory([0, 1])
        let first = try routing.select(pane: 0)
        XCTAssertEqual(try routing.capture(), first)
        XCTAssertThrowsError(try routing.validateAdmission(first))
        routing.didApplyOutput(first)
        XCTAssertNoThrow(try routing.validateAdmission(first))
        let second = try routing.select(pane: 1)
        XCTAssertThrowsError(try routing.validateAdmission(first))
        XCTAssertNoThrow(try routing.validateDelivery(first), "old queued bytes retain their live destination")
        routing.didApplyOutput(first)
        XCTAssertFalse(routing.current.ready)
        routing.didApplyOutput(second)
        XCTAssertNoThrow(try routing.validateAdmission(second))
        let again = try routing.select(pane: 0)
        XCTAssertNotEqual(again, first)
        routing.didApplyOutput(first)
        XCTAssertFalse(routing.current.ready)
        routing.didApplyOutput(again)
        XCTAssertThrowsError(try routing.validateAdmission(first))
        XCTAssertNoThrow(try routing.validateDelivery(first))
    }

    func testObservedRemovalAndReusedNumberRetireEveryOldWriter() throws {
        let routing = TerminalMuxInputRouting()
        try routing.replaceInventory([4, 5])
        let old = try routing.select(pane: 4)
        routing.didApplyOutput(old)
        routing.remove(pane: 4)
        XCTAssertNil(routing.current.destination)
        XCTAssertThrowsError(try routing.capture())
        XCTAssertThrowsError(try routing.validateDelivery(old))
        try routing.replaceInventory([4, 5])
        XCTAssertNil(routing.current.destination, "inventory cannot silently choose a replacement")
        let replacement = try routing.select(pane: 4)
        routing.didApplyOutput(replacement)
        XCTAssertThrowsError(try routing.validateDelivery(old))
        XCTAssertNoThrow(try routing.validateDelivery(replacement))
    }

    func testInventoryReorderingPreservesRegistrationButMissingPaneDoesNot() throws {
        let routing = TerminalMuxInputRouting()
        try routing.replaceInventory([1, 2, 3])
        let first = try routing.select(pane: 1)
        routing.didApplyOutput(first)
        let original = routing.current
        try routing.replaceInventory([3, 1, 2])
        XCTAssertEqual(routing.current, original)
        XCTAssertEqual(try routing.select(pane: 1), first)
        try routing.replaceInventory([2, 3])
        XCTAssertNil(routing.current.destination)
        XCTAssertThrowsError(try routing.validateDelivery(first))
    }

    func testExactPickerSurvivesUnrelatedChurnWhileRelativeChoiceExpires() throws {
        let routing = TerminalMuxInputRouting()
        try routing.replaceInventory([10, 20, 30])
        let source = try routing.select(pane: 10)
        routing.didApplyOutput(source)
        let picker = try routing.navigation(pane: 20)
        let next = try XCTUnwrap(routing.navigation(forward: true))
        try routing.replaceInventory([30, 10, 40, 20])
        XCTAssertNoThrow(try routing.validateNavigation(picker))
        XCTAssertThrowsError(try routing.validateNavigation(next))
        routing.remove(pane: 30)
        try routing.replaceInventory([10, 20])
        XCTAssertNoThrow(try routing.validateNavigation(picker))
        XCTAssertThrowsError(try routing.validateNavigation(next), "old order cannot revive a relative choice")
        XCTAssertEqual(routing.current.destination, source)
        XCTAssertTrue(routing.current.ready, "a picker is not an early change of input destination")
    }

    func testExactPickerStillRejectsTargetReuseSourceRoundTripAndReplacementRoute() throws {
        let routing = TerminalMuxInputRouting(), replacementRoute = TerminalMuxInputRouting()
        try routing.replaceInventory([10, 20, 30])
        try replacementRoute.replaceInventory([10, 20, 30])
        try routing.select(pane: 10); try replacementRoute.select(pane: 10)
        let removed = try routing.navigation(pane: 20)
        routing.remove(pane: 20)
        try routing.replaceInventory([10, 20, 30])
        XCTAssertThrowsError(try routing.validateNavigation(removed))
        let beforeVisit = try routing.navigation(pane: 20)
        try routing.select(pane: 30); try routing.select(pane: 10)
        XCTAssertThrowsError(try routing.validateNavigation(beforeVisit))
        let current = try routing.navigation(pane: 20)
        XCTAssertThrowsError(try replacementRoute.validateNavigation(current))
        routing.retire()
        XCTAssertThrowsError(try routing.validateNavigation(current))
    }

    func testEmptySourceChoiceCannotSurviveAVisitThatEndsAtEmptyAgain() throws {
        for removeDirectly in [false, true] {
            let routing = TerminalMuxInputRouting()
            try routing.replaceInventory([10, 20])
            let plan = try routing.navigation(pane: 20)
            _ = try routing.select(pane: 10)
            if removeDirectly {
                routing.remove(pane: 10)
            } else {
                try routing.replaceInventory([20])
            }
            XCTAssertNil(routing.current.destination)
            XCTAssertThrowsError(try routing.validateNavigation(plan),
                                 "returning to no source cannot revive a choice from before another visit")
        }
    }

    func testForeignConnectionAndRetiredConnectionNeverAdmitDelivery() throws {
        let first = TerminalMuxInputRouting(), second = TerminalMuxInputRouting()
        try first.replaceInventory([1]); try second.replaceInventory([1])
        let destination = try first.select(pane: 1)
        _ = try second.select(pane: 1)
        second.didApplyOutput(destination)
        XCTAssertFalse(second.current.ready)
        XCTAssertThrowsError(try second.validateDelivery(destination))
        first.retire(); first.retire(); first.didApplyOutput(destination)
        XCTAssertTrue(first.current.retired); XCTAssertFalse(first.current.ready)
        XCTAssertThrowsError(try first.capture())
        XCTAssertThrowsError(try first.validateDelivery(destination))
        XCTAssertThrowsError(try first.replaceInventory([1]))
        XCTAssertThrowsError(try first.select(pane: 1))
    }

    func testInvalidInventoriesLeaveCurrentAdmissionUntouched() throws {
        let routing = TerminalMuxInputRouting()
        try routing.replaceInventory([1])
        let first = try routing.select(pane: 1)
        routing.didApplyOutput(first)
        let state = routing.current
        for values in [[1, 1], [-1], Array(0...4096)] {
            XCTAssertThrowsError(try routing.replaceInventory(values))
            XCTAssertEqual(routing.current, state)
            XCTAssertNoThrow(try routing.validateAdmission(first))
        }
        XCTAssertThrowsError(try routing.select(pane: 9))
        XCTAssertEqual(routing.current, state)
    }

    func testObserversCanReadAndReenterWithoutDeadlockingOrReopeningAnOldVisit() throws {
        final class Seen: @unchecked Sendable {
            let lock = NSLock()
            var states: [TerminalMuxInputRouting.State] = []
        }
        let routing = TerminalMuxInputRouting(), seen = Seen()
        try routing.replaceInventory([1, 2])
        routing.observe { state in
            _ = routing.current
            seen.lock.withLock { seen.states.append(state) }
            if state.ready, state.destination?.paneID == 1 { _ = try? routing.select(pane: 2) }
        }
        let first = try routing.select(pane: 1)
        routing.didApplyOutput(first)
        XCTAssertEqual(routing.current.destination?.paneID, 2)
        XCTAssertFalse(routing.current.ready)
        XCTAssertThrowsError(try routing.validateAdmission(first))
        let revisions = seen.lock.withLock { seen.states.map(\.revision) }
        XCTAssertEqual(revisions, revisions.sorted())
        XCTAssertEqual(Set(revisions).count, revisions.count)
        routing.removeObserver()
        let count = seen.lock.withLock { seen.states.count }
        routing.retire()
        XCTAssertEqual(seen.lock.withLock { seen.states.count }, count)
    }

    func testConcurrentSelectionAndOldOutputCannotExceedTheCurrentVisit() throws {
        let routing = TerminalMuxInputRouting()
        try routing.replaceInventory(Array(0..<64))
        DispatchQueue.concurrentPerform(iterations: 2000) { index in
            if let ticket = try? routing.select(pane: index % 64) {
                routing.didApplyOutput(ticket)
                _ = try? routing.validateDelivery(ticket)
            }
        }
        let current = try routing.capture()
        routing.didApplyOutput(current)
        XCTAssertNoThrow(try routing.validateAdmission(current))
        XCTAssertLessThanOrEqual(routing.current.revision, 4001)
    }
}

private actor MuxOutputConsumer: TerminalSessionConsumer {
    private var release: CheckedContinuation<Void, Never>?
    private var arrival: CheckedContinuation<Void, Never>?
    private var entered = false, finished = false
    private(set) var waiting = false
    var failure = false
    func waitUntilReceiving() async {
        guard !entered else { return }
        await withCheckedContinuation { arrival = $0 }
    }
    func receive(_ update: TerminalSessionUpdate, source: TerminalSource) async throws {
        entered = true; waiting = true
        let started = arrival; arrival = nil; started?.resume()
        // Completion is a latched event, including when the test releases the
        // consumer before this continuation has been installed.
        if !finished { await withCheckedContinuation { release = $0 } }
        waiting = false
        if failure { throw TerminalInputError.unavailable }
    }
    func receive(_ outcomes: [TerminalInputOutcome], source: TerminalSource) async throws {}
    func finish(failing: Bool = false) {
        failure = failing; finished = true
        let pending = release; release = nil; pending?.resume()
    }
}

private actor MuxOutputTransport: TerminalSessionTransport {
    nonisolated let identity: TerminalConnectionIdentity
    nonisolated let inputSignal = TerminalSessionSignal()
    nonisolated let routing = TerminalMuxInputRouting()
    private var update: TerminalSessionUpdate?
    private var idle: CheckedContinuation<TerminalSessionUpdate, Error>?
    private var closed = false, woken = false
    private(set) var applications = 0
    init() throws {
        identity = try .init(workspaceID: "workspace", machineID: "machine", routeID: "route", routeRevision: 1,
                             transportID: UUID(), channelID: UUID())
        try routing.replaceInventory([1, 2])
        let destination = try routing.select(pane: 1)
        update = .init(output: Data("complete redraw".utf8), muxDestination: destination)
    }
    func service() async throws -> TerminalSessionUpdate {
        guard !closed else { throw TerminalInputError.unavailable }
        if let update { self.update = nil; return update }
        if woken { woken = false; return .init(output: Data()) }
        return try await withCheckedThrowingContinuation { idle = $0 }
    }
    func wakeService() async {
        guard !closed else { return }
        let pending = idle; idle = nil
        if pending == nil { woken = true }
        pending?.resume(returning: .init(output: Data()))
    }
    func writeSome(_ bytes: Data) async throws -> TerminalTransportWrite { .accepted(bytes.count) }
    func didApplyOutput(_ update: TerminalSessionUpdate) async {
        applications += 1
        if let destination = update.muxDestination { routing.didApplyOutput(destination) }
    }
    func close() async {
        guard !closed else { return }
        closed = true; woken = false; update = nil
        routing.retire(); inputSignal.finish()
        let pending = idle; idle = nil; pending?.resume(throwing: TerminalInputError.unavailable)
    }
}

final class TerminalMuxOutputFenceTests: XCTestCase, @unchecked Sendable {
    func testReadinessWaitsForActualConsumerSuccess() async throws {
        let transport = try MuxOutputTransport(), coordinator = try TerminalInputCoordinator()
        let consumer = MuxOutputConsumer()
        let pump = try await TerminalSessionPump.attach(transport, coordinator: coordinator)
        let run = Task { try await pump.run(consumer: consumer) }
        await consumer.waitUntilReceiving()
        let waiting = await consumer.waiting
        XCTAssertTrue(waiting)
        XCTAssertFalse(transport.routing.current.ready)
        let before = await transport.applications
        XCTAssertEqual(before, 0)
        await consumer.finish()
        for _ in 0..<10_000 { if transport.routing.current.ready { break }; await Task.yield() }
        XCTAssertTrue(transport.routing.current.ready)
        pump.requestStop(); _ = try await run.value
    }

    func testConsumerFailureNeverEnablesInput() async throws {
        let transport = try MuxOutputTransport(), coordinator = try TerminalInputCoordinator()
        let consumer = MuxOutputConsumer()
        let pump = try await TerminalSessionPump.attach(transport, coordinator: coordinator)
        let run = Task { try await pump.run(consumer: consumer) }
        await consumer.waitUntilReceiving()
        await consumer.finish(failing: true)
        let result = try await run.value, applied = await transport.applications
        XCTAssertEqual(result, .consumerFailed); XCTAssertEqual(applied, 0)
        XCTAssertFalse(transport.routing.current.ready)
    }

    func testCancellationDuringConsumerDoesNotAcknowledgeItsLateResult() async throws {
        let transport = try MuxOutputTransport(), coordinator = try TerminalInputCoordinator()
        let consumer = MuxOutputConsumer()
        let pump = try await TerminalSessionPump.attach(transport, coordinator: coordinator)
        let run = Task { try await pump.run(consumer: consumer) }
        await consumer.waitUntilReceiving()
        pump.requestStop()
        await consumer.finish()
        _ = try await run.value
        let applied = await transport.applications
        XCTAssertEqual(applied, 0)
        XCTAssertFalse(transport.routing.current.ready)
    }

    func testOldConsumedOutputCannotEnableANewerPane() async throws {
        let transport = try MuxOutputTransport(), coordinator = try TerminalInputCoordinator()
        let consumer = MuxOutputConsumer()
        let pump = try await TerminalSessionPump.attach(transport, coordinator: coordinator)
        let run = Task { try await pump.run(consumer: consumer) }
        await consumer.waitUntilReceiving()
        _ = try transport.routing.select(pane: 2)
        await consumer.finish()
        for _ in 0..<10_000 { if await transport.applications > 0 { break }; await Task.yield() }
        XCTAssertEqual(transport.routing.current.destination?.paneID, 2)
        XCTAssertFalse(transport.routing.current.ready)
        pump.requestStop(); _ = try await run.value
    }
}
