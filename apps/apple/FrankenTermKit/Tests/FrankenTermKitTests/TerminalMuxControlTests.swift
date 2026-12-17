import Foundation
import XCTest
@testable import FrankenTermKit

private func queryPane(_ id: Int) -> TerminalMuxPane {
    .init(paneId: id, tabId: id, windowId: 0, tabTitle: "", title: "p\(id)", workspace: "default",
          workingDir: nil, size: .init(rows: 24, cols: 80), isActive: id == 1, isZoomed: false)
}
private func phoneSizedPane(_ id: Int, tab: Int? = nil, window: Int = 0,
                            rows: Int = 40, columns: Int = 54) -> TerminalMuxPane {
    .init(paneId: id, tabId: tab ?? id, windowId: window, tabTitle: "", title: "p\(id)", workspace: "default",
          workingDir: nil, size: .init(rows: rows, cols: columns), isActive: id == 1, isZoomed: false)
}
private func paneIdentity(_ id: Int, run: Data = Data(repeating: 0x1c, count: 16),
                          registration: UInt8 = 0x27) throws -> TerminalMuxPaneIdentity {
    var durable = Data(repeating: 0, count: 16)
    for byte in 0..<8 { durable[byte] = UInt8(truncatingIfNeeded: (id + 1) >> (byte * 8)) }
    var live = durable; live[15] = registration
    return try .init(incarnation: run, durablePaneID: durable, registration: live)
}
private func queryResults(_ count: Int, request: UInt64 = 1, text: String = "a match", error: String? = nil) -> TerminalMuxSearchResults {
    .init(search: request, matches: (0..<count).map {
        .init(row: Int64($0 + 5), startColumn: 1, endRow: Int64($0 + 5), endColumn: 4, text: text)
    }, searchedRows: 100, error: error)
}
private let queryNeedle = TerminalMuxControl.SearchQuery(text: "needle", caseSensitive: false, regex: false)

final class TerminalMuxControlTests: XCTestCase {
    func testEmptyMuxCreatesOneReviewedShellWithoutSelectingOrGrantingInput() throws {
        let control = TerminalMuxControl(), run = Data(repeating: 0x31, count: 16)
        control.publish(panes: [], shown: nil); control.setVisible(true)
        XCTAssertFalse(control.canCreateShell, "the authenticated server run must be known")
        control.enableShellCreation(incarnation: run)
        let plan = try control.prepareShellCreation(workspace: "default")
        XCTAssertEqual(plan.rows, 24); XCTAssertEqual(plan.columns, 80)
        try control.requestShellCreation(plan)
        XCTAssertFalse(control.canCreateShell)
        XCTAssertThrowsError(try control.requestShellCreation(plan), "a confirmation is single-use")
        XCTAssertEqual(control.takeShellCreation(), plan)
        XCTAssertNil(control.takeShellCreation(), "the transport consumes the request once")
        control.shellCreationAdmitted(plan.id, request: 51)
        XCTAssertFalse(control.finishShellCreation(request: 50, outcome: .created(pane: 9, tab: 7, window: 4)))
        XCTAssertTrue(control.finishShellCreation(request: 51, outcome: .created(pane: 9, tab: 7, window: 4)))
        XCTAssertEqual(control.current.shellCreation?.outcome, .created(pane: 9, tab: 7, window: 4))
        control.publish(panes: [queryPane(9)], shown: nil)
        XCTAssertNil(control.current.shown)
        XCTAssertNil(control.inputRouting.current.destination)
        XCTAssertFalse(control.inputRouting.current.ready)
        XCTAssertTrue(control.canCreateShell)
        XCTAssertFalse(control.finishShellCreation(request: 51, outcome: .failed(reason: "late duplicate", uncertain: true)))
    }

    func testShellReviewIsBoundToConnectionAndInvalidatedByLostFocus() throws {
        let run = Data(repeating: 0x31, count: 16)
        let first = TerminalMuxControl(), replacement = TerminalMuxControl()
        for control in [first, replacement] {
            control.setVisible(true); control.enableShellCreation(incarnation: run)
        }
        let plan = try first.prepareShellCreation(workspace: "work")
        XCTAssertThrowsError(try replacement.requestShellCreation(plan), "the same server run is not the same connection")
        first.setSizeControlEnabled(false)
        first.setSizeControlEnabled(true)
        XCTAssertThrowsError(try first.requestShellCreation(plan), "returning focus cannot revive a review")
        let next = try first.prepareShellCreation(workspace: "work")
        first.setVisible(false); first.setVisible(true)
        XCTAssertThrowsError(try first.requestShellCreation(next))
        let queued = try first.prepareShellCreation(workspace: "work")
        try first.requestShellCreation(queued)
        first.setVisible(false); first.setVisible(true)
        XCTAssertNil(first.takeShellCreation(), "returning cannot revive an unsent request")
        XCTAssertEqual(first.current.shellCreation?.outcome,
                       .failed(reason: "The connection is no longer active.", uncertain: false))
    }

    func testShellCreationFollowsInputPermissionAndValidatesBounds() throws {
        let observer = TerminalMuxControl(accessMode: .viewOnly)
        observer.setVisible(true); observer.enableShellCreation(incarnation: Data(repeating: 1, count: 16))
        XCTAssertFalse(TerminalMuxAccessMode.viewOnly.permitsShellCreation)
        XCTAssertThrowsError(try observer.prepareShellCreation(workspace: "default"))
        // A connection that can type can open a tab, at the shared size too.
        for mode in [TerminalMuxAccessMode.inputOnly, .interactive] {
            let control = TerminalMuxControl(accessMode: mode)
            control.setVisible(true); control.enableShellCreation(incarnation: Data(repeating: 1, count: 16))
            XCTAssertTrue(mode.permitsShellCreation)
            XCTAssertNoThrow(try control.prepareShellCreation(workspace: "default"))
        }
        let control = TerminalMuxControl()
        control.setVisible(true)
        for run in [Data(), Data(repeating: 0, count: 16), Data(repeating: 1, count: 15)] {
            control.enableShellCreation(incarnation: run)
            XCTAssertFalse(control.canCreateShell)
        }
        control.enableShellCreation(incarnation: Data(repeating: 1, count: 16))
        for workspace in ["", "bad\nworkspace", "bad\u{0}workspace", String(repeating: "界", count: 86)] {
            XCTAssertThrowsError(try control.prepareShellCreation(workspace: workspace))
        }
        for (rows, columns) in [(0, 80), (24, 0), (513, 1), (1, 513), (512, 65)] {
            XCTAssertThrowsError(try control.prepareShellCreation(workspace: "default", rows: rows, columns: columns))
        }
        XCTAssertNoThrow(try control.prepareShellCreation(workspace: "开发", rows: 512, columns: 64))
    }

    func testClosingMarksOnlyClaimedShellCreationUncertainAndNeverRequeues() throws {
        for claimed in [false, true] {
            let control = TerminalMuxControl()
            control.setVisible(true); control.enableShellCreation(incarnation: Data(repeating: 1, count: 16))
            let plan = try control.prepareShellCreation(workspace: "default")
            try control.requestShellCreation(plan)
            if claimed { XCTAssertEqual(control.takeShellCreation(), plan) }
            control.endQueries()
            XCTAssertNil(control.takeShellCreation())
            XCTAssertFalse(control.canCreateShell)
            XCTAssertEqual(control.current.shellCreation?.outcome,
                .failed(reason: "The connection closed before confirmation.", uncertain: claimed))
            if claimed {
                control.shellCreationAdmitted(plan.id, request: 31)
                XCTAssertEqual(control.current.shellCreation?.outcome,
                    .failed(reason: "The connection closed before confirmation.", uncertain: true),
                    "late serial publication cannot revive a closed operation")
                XCTAssertTrue(control.finishShellCreation(request: 31, outcome: .created(pane: 9, tab: 7, window: 4)),
                              "a correlated receipt drained during close can settle the unknown outcome")
            }
        }
    }

    func testNativeAdmissionRefusalCanSettleCloseUncertaintyWithoutRetry() throws {
        let control = TerminalMuxControl()
        control.setVisible(true); control.enableShellCreation(incarnation: Data(repeating: 1, count: 16))
        let plan = try control.prepareShellCreation(workspace: "default")
        try control.requestShellCreation(plan)
        _ = control.takeShellCreation()
        control.endQueries()
        control.shellCreationRejected(plan.id, reason: "unsupported peer")
        XCTAssertEqual(control.current.shellCreation?.outcome, .failed(reason: "unsupported peer", uncertain: false))
        XCTAssertNil(control.takeShellCreation())
    }

    func testShellCompletionKeepsExistingPaneVisitAndSharedSizePermission() throws {
        let control = TerminalMuxControl(), routing = control.inputRouting
        try routing.replaceInventory([1])
        let destination = try routing.select(pane: 1)
        routing.didApplyOutput(destination)
        control.publish(panes: [queryPane(1)], shown: 1); control.setVisible(true)
        control.enableShellCreation(incarnation: Data(repeating: 1, count: 16))
        let plan = try control.prepareShellCreation(workspace: "work")
        try control.requestShellCreation(plan)
        _ = control.takeShellCreation(); control.shellCreationAdmitted(plan.id, request: 71)
        XCTAssertTrue(control.finishShellCreation(request: 71, outcome: .failed(reason: "busy", uncertain: false)))
        XCTAssertEqual(control.current.shown, 1)
        XCTAssertEqual(routing.current.destination, destination)
        XCTAssertTrue(routing.current.ready)
        XCTAssertTrue(control.controlsSize)
        XCTAssertNil(control.takeShellCreation(), "a refusal never schedules a retry")
    }

    func testRefusedFitKeepsInputButStopsViewportResizesForOnlyThatVisit() throws {
        let control = TerminalMuxControl(), routing = control.inputRouting
        try routing.replaceInventory([1, 2])
        let first = try routing.select(pane: 1)
        let panes = [queryPane(1), queryPane(2)]
        control.publish(panes: panes, shown: 1)
        XCTAssertFalse(control.acceptsViewportResize)
        control.setVisible(true)
        XCTAssertTrue(control.acceptsViewportResize)
        control.recordRefusedFit(pane: 1)
        XCTAssertFalse(control.acceptsViewportResize)
        XCTAssertFalse(routing.current.ready, "the refusal is not a frame")
        control.didApplyPaneOutput(first)
        try routing.validateAdmission(first)
        XCTAssertNil(control.current.notice)
        let revision = control.current.revision
        control.recordRefusedFit(pane: 1)
        XCTAssertEqual(control.current.revision, revision)
        control.publish(panes: panes, shown: 1)
        control.setVisible(false)
        control.setVisible(true)
        XCTAssertEqual(control.current.refusedFitPane, 1)
        XCTAssertFalse(control.acceptsViewportResize)

        _ = try routing.select(pane: 2)
        control.publish(shown: 2)
        control.recordRefusedFit(pane: 1)
        XCTAssertNil(control.current.refusedFitPane)
        XCTAssertTrue(control.acceptsViewportResize)
        XCTAssertThrowsError(try routing.validateAdmission(first))
        control.recordRefusedFit(pane: 2)
        control.remove(pane: 2)
        XCTAssertNil(control.current.refusedFitPane)
        XCTAssertFalse(control.acceptsViewportResize)
        control.publish(shown: 1)
        XCTAssertTrue(control.acceptsViewportResize)
    }

    func testVisibleCompanionCanRelinquishSizeWithoutChangingInputOrSelection() throws {
        for mode in [TerminalMuxAccessMode.viewOnly, .inputOnly, .interactive] {
            let control = TerminalMuxControl(accessMode: mode), routing = control.inputRouting
            try routing.replaceInventory([1])
            let destination = try routing.select(pane: 1)
            routing.didApplyOutput(destination)
            control.publish(panes: [queryPane(1)], shown: 1); control.setVisible(true)
            let before = control.current.revision
            control.setSizeControlEnabled(false)
            XCTAssertFalse(control.controlsSize)
            XCTAssertFalse(control.acceptsViewportResize)
            XCTAssertTrue(control.current.visible)
            XCTAssertEqual(control.current.shown, 1)
            XCTAssertEqual(routing.current.destination, destination)
            XCTAssertEqual(routing.permitsInput, mode.permitsInput)
            XCTAssertNotEqual(control.current.revision, before)
            let released = control.current.revision
            control.setSizeControlEnabled(false)
            XCTAssertEqual(control.current.revision, released, "repeated layout does not generate work")
            control.setSizeControlEnabled(true)
            XCTAssertEqual(control.controlsSize, mode.controlsSize, "presentation cannot escalate connection permission")
            XCTAssertEqual(control.acceptsViewportResize, mode.controlsSize)
            XCTAssertEqual(routing.current.destination, destination)
        }
    }

    func testOversizedViewKeepsSiblingNavigationAndRequiresFreshOutputForInput() throws {
        for mode in [TerminalMuxAccessMode.viewOnly, .inputOnly] {
            let control = TerminalMuxControl(accessMode: mode), routing = control.inputRouting
            try routing.replaceInventory([1, 2])
            let first = try routing.select(pane: 1)
            control.publish(panes: [queryPane(1), queryPane(2)], shown: 1)
            control.setVisible(true)
            control.didApplyPaneOutput(first)
            try control.suspendOversizedPane(1)
            XCTAssertTrue(control.current.paneTooLargeToView)
            XCTAssertNil(control.current.failure)
            let search = control.search(queryNeedle, panes: [1])
            XCTAssertEqual(control.takeSearch()?.id, search)
            XCTAssertFalse(control.controlsSize)
            XCTAssertThrowsError(try routing.validateAdmission(first))
            let resumed = try routing.capture()
            XCTAssertNotEqual(resumed, first)
            control.didApplyPaneOutput(first)
            XCTAssertTrue(control.current.paneTooLargeToView)
            XCTAssertFalse(routing.current.ready)
            control.didApplyPaneOutput(resumed)
            XCTAssertFalse(control.current.paneTooLargeToView)
            XCTAssertTrue(routing.current.ready)

            try control.suspendOversizedPane(1)
            let paused = try routing.capture()
            let sibling = try routing.navigation(pane: 2)
            try control.request(sibling)
            XCTAssertEqual(control.takeRequest(), 2)
            let other = try routing.select(pane: 2)
            control.publish(shown: 2)
            XCTAssertFalse(control.current.paneTooLargeToView)
            XCTAssertThrowsError(try control.suspendOversizedPane(1))
            control.didApplyPaneOutput(paused)
            XCTAssertFalse(routing.current.ready)
            control.didApplyPaneOutput(other)
            XCTAssertTrue(routing.current.ready)
            if mode.permitsInput {
                XCTAssertNoThrow(try routing.validateAdmission(other))
            } else {
                XCTAssertThrowsError(try routing.validateAdmission(other))
            }
        }
    }

    func testInputPermissionDoesNotGrantSharedGeometryPermission() throws {
        let cases: [(TerminalMuxAccessMode, input: Bool, size: Bool)] = [
            (.viewOnly, false, false), (.inputOnly, true, false), (.interactive, true, true)
        ]
        for (mode, input, size) in cases {
            let control = TerminalMuxControl(accessMode: mode), routing = control.inputRouting
            XCTAssertEqual(mode.permitsInput, input)
            XCTAssertEqual(mode.controlsSize, size)
            XCTAssertEqual(routing.permitsInput, input)
            try routing.replaceInventory([1])
            let destination = try routing.select(pane: 1)
            control.publish(panes: [queryPane(1)], shown: 1)
            control.setVisible(true); control.setMouseGrabbed(true)
            XCTAssertThrowsError(try routing.validateAdmission(destination), "input waits for applied output")
            routing.didApplyOutput(destination)
            XCTAssertTrue(routing.current.ready, "observers also receive an output witness")
            if input {
                XCTAssertNoThrow(try routing.validateAdmission(destination))
                try control.click(column: 79, row: 23, destination: destination)
                let pointer = try XCTUnwrap(routing.takePointer())
                XCTAssertEqual(pointer.destination, destination)
                XCTAssertEqual(pointer.action, .click(column: 79, row: 23))
                control.setVisible(false)
                XCTAssertThrowsError(try control.click(column: 79, row: 23, destination: destination))
                XCTAssertNoThrow(try routing.validateDelivery(destination), "hiding preserves previously admitted bytes")
            } else {
                XCTAssertThrowsError(try routing.validateAdmission(destination))
                XCTAssertThrowsError(try routing.validateDelivery(destination))
                XCTAssertThrowsError(try control.click(column: 79, row: 23, destination: destination))
                XCTAssertFalse(routing.hasPendingPointers)
            }
            routing.retire()
            XCTAssertThrowsError(try routing.validateDelivery(destination))
        }
    }

    func testASearchFillsInPaneByPaneAndAReplacedOneIsIgnored() throws {
        let control = TerminalMuxControl()
        try control.inputRouting.replaceInventory([1, 2, 3])
        control.publish(panes: [queryPane(1), queryPane(2), queryPane(3)], shown: 1)
        final class Wakes: @unchecked Sendable { let lock = NSLock(); var count = 0 }
        let wakes = Wakes()
        control.setWaker { wakes.lock.withLock { wakes.count += 1 } }
        let first = control.search(queryNeedle, panes: [1, 2, 3])
        XCTAssertEqual(wakes.lock.withLock { wakes.count }, 1, "the transport is woken to send it")
        XCTAssertEqual(control.takeSearch()?.panes, [1, 2, 3])
        XCTAssertNil(control.takeSearch(), "a search is sent once")
        control.deliver(search: first, pane: 2, results: queryResults(2))
        XCTAssertEqual(control.current.search?.pending, [1, 3])
        XCTAssertEqual(control.current.search?.results[2]?.matches.count, 2)
        control.remove(pane: 3)
        XCTAssertEqual(control.current.search?.pending, [1])
        let second = control.search(queryNeedle, panes: [1])
        control.deliver(search: first, pane: 1, results: queryResults(9))
        XCTAssertEqual(control.current.search?.id, second)
        XCTAssertNil(control.current.search?.results[1])
        control.deliver(search: second, pane: 1, results: queryResults(0, error: "regex parse error"))
        XCTAssertEqual(control.current.search?.pending, [])
        XCTAssertEqual(control.current.search?.results[1]?.error, "regex parse error")
        control.clearSearch()
        XCTAssertNil(control.current.search)
        XCTAssertNil(control.takeSearch())
    }

    func testContextIsReadOnceAndOnlyItsOwnAnswerLands() throws {
        let control = TerminalMuxControl()
        control.publish(panes: [queryPane(4)], shown: 4)
        control.readContext(pane: 4, row: 100, before: 2, after: 3)
        let request = try XCTUnwrap(control.takeContext())
        XCTAssertEqual(request.pane, 4); XCTAssertEqual(request.first, 98); XCTAssertEqual(request.count, 6)
        XCTAssertNil(control.takeContext()); XCTAssertNil(control.current.context?.lines)
        control.deliver(context: UUID(), lines: [])
        XCTAssertNil(control.current.context?.lines, "another request's rows are ignored")
        let line = TerminalMuxContextLine(row: 100, text: "hit")
        control.deliver(context: request.id, lines: [line])
        XCTAssertEqual(control.current.context?.lines, [line])
    }

    func testReentrantClearCannotLeaveAnObsoleteSearchOrContextQueued() {
        let control = TerminalMuxControl()
        control.publish(panes: [queryPane(1)], shown: 1)
        control.observe { state in
            if state.search != nil { control.clearSearch() }
            if state.context != nil { control.clearContext() }
        }
        _ = control.search(queryNeedle, panes: [1])
        XCTAssertNil(control.current.search); XCTAssertNil(control.takeSearch())
        control.readContext(pane: 1, row: 5)
        XCTAssertNil(control.current.context); XCTAssertNil(control.takeContext())
    }

    func testInvalidQueryAndPaneSetsNeverProduceWorkOrRetainOversizedText() {
        let control = TerminalMuxControl()
        control.publish(panes: (0..<129).map(queryPane), shown: 0)
        for panes in [[], [-1], [0, 0], [130], Array(0..<129)] {
            _ = control.search(queryNeedle, panes: panes)
            XCTAssertNotNil(control.current.search?.issue); XCTAssertNil(control.takeSearch())
            XCTAssertTrue(control.current.search?.pending.isEmpty == true)
        }
        for text in ["", String(repeating: "é", count: 2049)] {
            _ = control.search(.init(text: text, caseSensitive: false, regex: false), panes: [0])
            XCTAssertNil(control.takeSearch()); XCTAssertEqual(control.current.search?.query.text, "")
        }
        _ = control.search(.init(text: String(repeating: "é", count: 2048), caseSensitive: true, regex: true), panes: [0])
        XCTAssertEqual(control.takeSearch()?.query.text.utf8.count, 4096)
    }

    func testForeignPaneDuplicateAndStaleAnswersCannotReplaceResults() throws {
        let control = TerminalMuxControl()
        try control.inputRouting.replaceInventory([1, 2])
        control.publish(panes: [queryPane(1), queryPane(2)], shown: 1)
        let id = control.search(queryNeedle, panes: [1])
        let before = control.current.revision
        control.deliver(search: id, pane: 2, results: queryResults(1))
        XCTAssertEqual(control.current.revision, before)
        control.deliver(search: id, pane: 1, results: queryResults(1))
        let answer = try XCTUnwrap(control.current.search)
        control.deliver(search: id, pane: 1, results: queryResults(8))
        XCTAssertEqual(control.current.search, answer)
    }

    func testResultCountAndTextBudgetsAreSharedAcrossAllPanes() throws {
        let control = TerminalMuxControl()
        try control.inputRouting.replaceInventory(Array(1...10))
        control.publish(panes: (1...10).map(queryPane), shown: 1)
        var id = control.search(queryNeedle, panes: Array(1...10))
        for pane in 1...5 { control.deliver(search: id, pane: pane, results: queryResults(128)) }
        var search = try XCTUnwrap(control.current.search)
        XCTAssertEqual(search.results.values.reduce(0) { $0 + $1.matches.count }, 512)
        XCTAssertTrue(search.limitReached); XCTAssertTrue(search.pending.isEmpty); XCTAssertNotNil(search.issue)
        id = control.search(queryNeedle, panes: Array(1...10))
        let text = String(repeating: "x", count: 16 * 1024)
        for pane in 1...5 { control.deliver(search: id, pane: pane, results: queryResults(8, text: text)) }
        search = try XCTUnwrap(control.current.search)
        XCTAssertEqual(search.results.values.reduce(0) { sum, value in sum + value.matches.reduce(0) { $0 + $1.text.utf8.count } }, 512 * 1024)
        XCTAssertTrue(search.limitReached); XCTAssertTrue(search.pending.isEmpty)
    }

    func testMalformedMatchCoordinatesAndOversizedErrorsAreBounded() throws {
        let control = TerminalMuxControl()
        try control.inputRouting.replaceInventory([1])
        control.publish(panes: [queryPane(1)], shown: 1)
        let bad: [TerminalMuxSearchMatch] = [
            .init(row: -1, startColumn: 0, endRow: 0, endColumn: 1, text: "x"),
            .init(row: 1, startColumn: 5, endRow: 1, endColumn: 4, text: "x"),
            .init(row: 3, startColumn: 0, endRow: 2, endColumn: 0, text: "x"),
            .init(row: 1, startColumn: Int.max, endRow: 1, endColumn: Int.max, text: "x")
        ]
        for match in bad {
            let id = control.search(queryNeedle, panes: [1])
            control.deliver(search: id, pane: 1, results: .init(search: 1, matches: [match], searchedRows: 20, error: nil))
            XCTAssertNotNil(control.current.search?.results[1]?.error)
            XCTAssertTrue(control.current.search?.results[1]?.matches.isEmpty == true)
        }
        let id = control.search(queryNeedle, panes: [1])
        control.deliver(search: id, pane: 1, results: queryResults(0, error: String(repeating: "x", count: 20_000)))
        XCTAssertLessThan(try XCTUnwrap(control.current.search?.results[1]?.error).utf8.count, 512)
        let duplicateID = control.search(queryNeedle, panes: [1]), match = queryResults(1).matches[0]
        control.deliver(search: duplicateID, pane: 1, results: .init(search: 1, matches: [match, match], searchedRows: 20, error: nil))
        XCTAssertNotNil(control.current.search?.results[1]?.error)
    }

    func testContextIntegerExtremesAndWrongRowsCannotCrashOrLeakIntoReader() throws {
        let control = TerminalMuxControl(); control.publish(panes: [queryPane(1)], shown: 1)
        for (row, before, after) in [(Int64.min, 0, 0), (.max, 0, 0), (0, Int.max, 0), (0, 0, Int.max), (1, -1, 0), (1, 128, 128)] {
            control.readContext(pane: 1, row: row, before: before, after: after)
            XCTAssertNil(control.takeContext()); XCTAssertNotNil(control.current.context?.error)
        }
        control.readContext(pane: 1, row: 0)
        let request = try XCTUnwrap(control.takeContext())
        XCTAssertEqual(request.first, 0); XCTAssertEqual(request.count, 13)
        control.deliver(context: request.id, lines: [.init(row: .max, text: "wrong row")])
        XCTAssertNotNil(control.current.context?.error); XCTAssertTrue(control.current.context?.lines?.isEmpty == true)
        for lines in [[TerminalMuxContextLine(row: 5, text: "a"), .init(row: 4, text: "b")],
                      [.init(row: 5, text: String(repeating: "x", count: 16_385))],
                      [.init(row: 5, text: "a"), .init(row: 5, text: "b")]] {
            control.readContext(pane: 1, row: 5)
            let request = try XCTUnwrap(control.takeContext())
            control.deliver(context: request.id, lines: lines)
            XCTAssertNotNil(control.current.context?.error)
        }
    }

    func testContextHasATotalTextBudgetAndNeverReplacesItsFirstAnswer() throws {
        let control = TerminalMuxControl(); control.publish(panes: [queryPane(1)], shown: 1)
        control.readContext(pane: 1, row: 12)
        let request = try XCTUnwrap(control.takeContext())
        control.deliver(context: request.id, lines: (0..<9).map { .init(row: Int64($0), text: String(repeating: "x", count: 16_384)) })
        let context = try XCTUnwrap(control.current.context)
        XCTAssertNotNil(context.error); XCTAssertTrue(context.lines?.isEmpty == true)
        control.deliver(context: request.id, lines: [.init(row: 12, text: "replacement")])
        XCTAssertEqual(control.current.context, context)
    }

    func testRoutingChangeBeforeMetadataPublicationExpiresResultActions() throws {
        let control = TerminalMuxControl()
        let routing = control.inputRouting
        try routing.replaceInventory([1, 2])
        _ = try routing.select(pane: 1)
        control.publish(panes: [queryPane(1), queryPane(2)], shown: 1)
        control.setVisible(true)
        let id = control.search(queryNeedle, panes: [2])
        let results = queryResults(1)
        let match = try XCTUnwrap(results.matches.first)
        control.deliver(search: id, pane: 2, results: results)
        let original = try XCTUnwrap(control.navigationForSearchMatch(match, pane: 2, searchID: id))

        routing.remove(pane: 2)
        try routing.replaceInventory([1, 2])
        XCTAssertNotNil(control.current.search?.results[2])
        XCTAssertNil(control.navigationForSearchMatch(match, pane: 2, searchID: id))
        control.readContext(pane: 2, row: match.row, searchID: id)
        XCTAssertNil(control.takeContext())
        XCTAssertNotNil(control.current.context?.error)
        control.clearSearch()
        XCTAssertThrowsError(try control.request(original))
        XCTAssertNil(control.takeRequest())
    }

    func testInventoryReplacementExpiresSearchContextAndNumericPaneReuse() throws {
        let control = TerminalMuxControl()
        try control.inputRouting.replaceInventory([1, 2])
        control.publish(panes: [queryPane(1), queryPane(2)], shown: 1)
        let id = control.search(queryNeedle, panes: [1, 2])
        control.deliver(search: id, pane: 1, results: queryResults(1))
        control.readContext(pane: 1, row: 5, searchID: id)
        let context = try XCTUnwrap(control.takeContext())
        control.publish(panes: [queryPane(2)], shown: 2)
        control.publish(panes: [queryPane(1), queryPane(2)], shown: 1)
        control.deliver(context: context.id, lines: [.init(row: 5, text: "old instance")])
        XCTAssertNotNil(control.current.context?.error)
        control.readContext(pane: 1, row: 5, searchID: id)
        XCTAssertNil(control.takeContext()); XCTAssertNotNil(control.current.context?.error)
        control.deliver(search: id, pane: 1, results: queryResults(2, text: "replacement"))
        let retained = try XCTUnwrap(control.current.search?.results[1])
        XCTAssertEqual(retained.matches, queryResults(1).matches)
        XCTAssertEqual(retained.searchedRows, 100)
        XCTAssertNil(control.navigationForSearchMatch(retained.matches[0], pane: 1, searchID: id))
    }

    func testCancellingAndClosingPreserveHitsButSettleSpinnersHonestly() throws {
        let control = TerminalMuxControl()
        try control.inputRouting.replaceInventory([1, 2])
        control.publish(panes: [queryPane(1), queryPane(2)], shown: 1)
        let id = control.search(queryNeedle, panes: [1, 2])
        control.deliver(search: id, pane: 1, results: queryResults(1))
        control.cancelSearch(UUID()); XCTAssertEqual(control.current.search?.pending, [2])
        control.cancelSearch(id)
        XCTAssertTrue(control.current.search?.pending.isEmpty == true)
        XCTAssertEqual(control.current.search?.results[1]?.matches.count, 1)
        XCTAssertNotNil(control.current.search?.issue); XCTAssertNil(control.takeSearch())
        _ = control.search(queryNeedle, panes: [1]); control.readContext(pane: 1, row: 5)
        control.endQueries()
        XCTAssertTrue(control.current.search?.pending.isEmpty == true)
        XCTAssertNotNil(control.current.search?.issue); XCTAssertNotNil(control.current.context?.error)
        XCTAssertNil(control.takeSearch()); XCTAssertNil(control.takeContext())
    }
}

private final class QueryClient: TerminalMuxClient, @unchecked Sendable {
    struct Call { let id: UInt64, pane: Int, text: String?, first: Int64?, count: Int? }
    var calls: [Call] = []
    var sequence: UInt64 = 0
    var fail = false, reuseID = false
    func receive(_ bytes: Data) throws {}
    func channelClosed() throws {}
    func outgoing(limit: Int) throws -> Data { Data() }
    func nextEvent() throws -> TerminalMuxEvent? { nil }
    func refreshPanes() throws {}
    func inspectPaneIdentity(pane: Int) throws {}
    func show(pane: Int) throws {}
    func hide(pane: Int) throws {}
    func write(pane: Int, bytes: Data) throws {}
    func paste(pane: Int, text: String) throws {}
    func resize(pane: Int, rows: Int, columns: Int) throws {}
    func restoreSize(pane: Int) throws {}
    private func next() throws -> UInt64 {
        if fail { throw TerminalMuxError.unavailable }
        if !reuseID { sequence += 1 }
        return sequence
    }
    func search(pane: Int, text: String, caseSensitive: Bool, regex: Bool) throws -> UInt64 {
        let id = try next(); calls.append(.init(id: id, pane: pane, text: text, first: nil, count: nil)); return id
    }
    func context(pane: Int, firstRow: Int64, count: Int) throws -> UInt64 {
        let id = try next(); calls.append(.init(id: id, pane: pane, text: nil, first: firstRow, count: count)); return id
    }
}

final class TerminalMuxQueryDriverTests: XCTestCase {
    private func fixture(_ count: Int = 10) -> (TerminalMuxControl, QueryClient, TerminalMuxQueryDriver) {
        let control = TerminalMuxControl(), client = QueryClient()
        XCTAssertNoThrow(try control.inputRouting.replaceInventory(Array(1...count)))
        control.publish(panes: (1...count).map(queryPane), shown: 1)
        return (control, client, TerminalMuxQueryDriver(client: client, control: control))
    }

    func testAllPanesAreScheduledInOrderWithOnlyThreeOutstanding() {
        let (control, client, driver) = fixture(128), now = ContinuousClock.now
        _ = control.search(queryNeedle, panes: Array(1...128))
        driver.step(now: now)
        XCTAssertEqual(client.calls.map(\.pane), [1, 2, 3])
        for index in 0..<128 {
            XCTAssertLessThanOrEqual(driver.outstandingCount, 3)
            let request = client.calls[index]
            driver.receive(pane: request.pane, results: queryResults(1, request: request.id), now: now)
            driver.step(now: now)
        }
        XCTAssertEqual(client.calls.map(\.pane), Array(1...128))
        XCTAssertEqual(driver.outstandingCount, 0)
        XCTAssertTrue(control.current.search?.pending.isEmpty == true)
        XCTAssertEqual(control.current.search?.results.count, 128)
    }

    func testRoutingReplacementBeforeDispatchAndDuringFlightDoesNotReadTheReplacementPane() throws {
        let (control, client, driver) = fixture(5), now = ContinuousClock.now
        _ = try control.inputRouting.select(pane: 1)
        let id = control.search(queryNeedle, panes: [1, 2, 3, 4, 5])
        driver.step(now: now)
        XCTAssertEqual(client.calls.map(\.pane), [1, 2, 3])

        // Routing has already replaced these registrations. The UI inventory
        // still lists the old pane numbers. Pane 2 was sent, pane 4 was queued.
        control.inputRouting.remove(pane: 2)
        control.inputRouting.remove(pane: 4)
        try control.inputRouting.replaceInventory([1, 2, 3, 4, 5])
        let sent = client.calls[1]
        driver.receive(pane: 2, results: queryResults(1, request: sent.id, text: "replacement output"), now: now)
        driver.step(now: now)
        XCTAssertEqual(client.calls.map(\.pane), [1, 2, 3, 5])
        XCTAssertEqual(driver.outstandingCount, 3)
        for pane in [2, 4] {
            let response = try XCTUnwrap(control.current.search?.results[pane])
            XCTAssertTrue(response.matches.isEmpty)
            XCTAssertEqual(response.searchedRows, 0)
            XCTAssertNotNil(response.error)
            XCTAssertFalse(control.isCurrentSearchPane(pane, searchID: id))
        }
        for call in client.calls where call.pane != 2 {
            driver.receive(pane: call.pane, results: queryResults(1, request: call.id), now: now)
            XCTAssertEqual(control.current.search?.results[call.pane]?.matches.count, 1)
        }
        XCTAssertTrue(control.current.search?.pending.isEmpty == true)
        XCTAssertEqual(driver.outstandingCount, 0)
    }

    func testAnUnregisteredPaneInThePresentationInventoryCannotBeSearched() throws {
        let (control, client, driver) = fixture(1)
        control.publish(panes: [queryPane(1), queryPane(2)], shown: 1)
        _ = control.search(queryNeedle, panes: [2, 1])
        driver.step()
        XCTAssertEqual(client.calls.map(\.pane), [1])
        let response = try XCTUnwrap(control.current.search?.results[2])
        XCTAssertTrue(response.matches.isEmpty)
        XCTAssertNotNil(response.error)
    }

    func testTenThousandReplacementsCannotForgetOrReplenishOutstandingWork() {
        let (control, client, driver) = fixture(), now = ContinuousClock.now
        for index in 0..<10_000 {
            _ = control.search(.init(text: "query-\(index)", caseSensitive: false, regex: false), panes: Array(1...10))
            driver.step(now: now)
        }
        XCTAssertEqual(client.calls.count, 3); XCTAssertEqual(driver.outstandingCount, 3)
        let old = client.calls[0]
        driver.receive(pane: old.pane, results: queryResults(1, request: old.id), now: now)
        XCTAssertTrue(control.current.search?.results.isEmpty == true)
        driver.step(now: now)
        XCTAssertEqual(client.calls.count, 4); XCTAssertEqual(client.calls.last?.text, "query-9999")
        XCTAssertEqual(driver.outstandingCount, 3)
    }

    func testTimeoutSettlesTheUIButRetainsRemoteDebtUntilAnActualReply() {
        let (control, client, driver) = fixture(), now = ContinuousClock.now
        _ = control.search(queryNeedle, panes: Array(1...10)); driver.step(now: now)
        driver.step(now: now + .seconds(10))
        XCTAssertEqual(driver.outstandingCount, 3); XCTAssertEqual(client.calls.count, 3)
        XCTAssertNotNil(control.current.search?.results[1]?.error)
        driver.step(now: now + .seconds(30))
        XCTAssertTrue(control.current.search?.pending.isEmpty == true); XCTAssertNotNil(control.current.search?.issue)
        XCTAssertEqual(driver.waitTimeout(maximum: .seconds(100), now: now + .seconds(30)), .seconds(100))
        _ = control.search(queryNeedle, panes: [1]); driver.step(now: now + .seconds(31))
        XCTAssertEqual(client.calls.count, 3)
        let old = client.calls[0]
        driver.receive(pane: old.pane, results: queryResults(1, request: old.id), now: now + .seconds(31))
        driver.step(now: now + .seconds(31))
        XCTAssertEqual(client.calls.count, 4)
        XCTAssertTrue(control.current.search?.results.isEmpty == true)
    }

    func testResponseAtTheDeadlineDoesNotPublishATimedOutHit() {
        let (control, client, driver) = fixture(1), now = ContinuousClock.now
        _ = control.search(queryNeedle, panes: [1]); driver.step(now: now)
        driver.receive(pane: 1, results: queryResults(1, request: client.calls[0].id), now: now + .seconds(10))
        XCTAssertTrue(control.current.search?.results[1]?.matches.isEmpty == true)
        XCTAssertNotNil(control.current.search?.results[1]?.error)
        XCTAssertEqual(driver.outstandingCount, 0)
    }

    func testContextHasItsOwnSlotAndResponsesRequireBothRequestAndPane() throws {
        let (control, client, driver) = fixture(), now = ContinuousClock.now
        _ = control.search(queryNeedle, panes: Array(1...10)); driver.step(now: now)
        control.readContext(pane: 1, row: 5); driver.step(now: now)
        XCTAssertEqual(client.calls.count, 4); XCTAssertEqual(driver.outstandingCount, 4)
        let context = try XCTUnwrap(client.calls.last)
        driver.receive(pane: 2, context: .init(request: context.id, lines: [.init(row: 5, text: "wrong pane")]), now: now)
        XCTAssertNotNil(control.current.context?.error); XCTAssertTrue(control.current.context?.lines?.isEmpty == true)
        XCTAssertTrue(control.current.search?.pending.isEmpty == true)
        _ = control.search(queryNeedle, panes: [1]); driver.step(now: now)
        XCTAssertEqual(client.calls.count, 4); XCTAssertNotNil(control.current.search?.issue)
    }

    func testAReplacedContextWaitsForTheActualPriorReadAndDoesNotShowItsRows() throws {
        let (control, client, driver) = fixture(), now = ContinuousClock.now
        control.readContext(pane: 1, row: 5); driver.step(now: now)
        let old = try XCTUnwrap(client.calls.last)
        control.readContext(pane: 2, row: 8); driver.step(now: now)
        XCTAssertEqual(client.calls.count, 1)
        driver.receive(pane: 1, context: .init(request: old.id, lines: [.init(row: 5, text: "old")]), now: now)
        XCTAssertNil(control.current.context?.lines)
        driver.step(now: now)
        let current = try XCTUnwrap(client.calls.last)
        XCTAssertEqual(current.pane, 2)
        driver.receive(pane: 2, context: .init(request: current.id, lines: [.init(row: 8, text: "new")]), now: now)
        XCTAssertEqual(control.current.context?.lines?.map(\.text), ["new"])
    }

    func testCancelledSearchDropsUnsentWorkButNotAcceptedReservations() {
        let (control, client, driver) = fixture(), now = ContinuousClock.now
        let id = control.search(queryNeedle, panes: Array(1...10)); driver.step(now: now)
        control.cancelSearch(id); driver.step(now: now)
        for call in client.calls { driver.receive(pane: call.pane, results: queryResults(1, request: call.id), now: now) }
        driver.step(now: now)
        XCTAssertEqual(client.calls.count, 3); XCTAssertEqual(driver.outstandingCount, 0)
        XCTAssertTrue(control.current.search?.results.isEmpty == true)
    }

    func testQueryAdmissionFailureAndReusedIDsDisableOnlyFurtherQueries() {
        for failing in [true, false] {
            let (control, client, driver) = fixture(), now = ContinuousClock.now
            client.fail = failing; client.reuseID = !failing
            _ = control.search(queryNeedle, panes: Array(1...10)); driver.step(now: now)
            XCTAssertNotNil(control.current.search?.issue)
            XCTAssertTrue(control.current.search?.pending.isEmpty == true)
            let sent = client.calls.count
            client.fail = false; client.reuseID = false
            _ = control.search(queryNeedle, panes: [1]); driver.step(now: now)
            XCTAssertEqual(client.calls.count, sent)
            XCTAssertFalse(control.inputRouting.current.retired)
        }
    }

    func testWrongResponseKindAndUnknownResponsesCannotFreeRequestSlots() {
        let (control, client, driver) = fixture(), now = ContinuousClock.now
        _ = control.search(queryNeedle, panes: [1, 2, 3]); driver.step(now: now)
        driver.receive(pane: 1, results: queryResults(1, request: 10_000), now: now)
        XCTAssertEqual(driver.outstandingCount, 3)
        driver.receive(pane: 1, context: .init(request: client.calls[0].id, lines: []), now: now)
        XCTAssertEqual(driver.outstandingCount, 3)
        XCTAssertNotNil(control.current.search?.issue)
    }

    func testRemovedPaneCannotReceiveAnOldReplyAfterReappearing() {
        let (control, client, driver) = fixture(), now = ContinuousClock.now
        _ = control.search(queryNeedle, panes: [1]); driver.step(now: now)
        control.remove(pane: 1); control.publish(panes: [queryPane(1)], shown: 1)
        driver.receive(pane: 1, results: queryResults(1, request: client.calls[0].id), now: now)
        XCTAssertTrue(control.current.search?.results[1]?.matches.isEmpty == true)
        XCTAssertNotNil(control.current.search?.results[1]?.error)
        XCTAssertEqual(driver.outstandingCount, 0)
    }

    func testContextTimeoutWhileWaitingForASlotEndsWithoutBusyLoop() {
        let (control, client, driver) = fixture(), now = ContinuousClock.now
        control.readContext(pane: 1, row: 5); driver.step(now: now)
        control.readContext(pane: 2, row: 8); driver.step(now: now + .seconds(1))
        driver.step(now: now + .seconds(11))
        XCTAssertEqual(client.calls.count, 1); XCTAssertEqual(driver.outstandingCount, 1)
        XCTAssertNotNil(control.current.context?.error)
        XCTAssertEqual(driver.waitTimeout(maximum: .seconds(20), now: now + .seconds(11)), .seconds(20))
    }

    func testRetirementSettlesAllQueriesAndNeverRestartsDispatch() {
        let (control, client, driver) = fixture(), now = ContinuousClock.now
        _ = control.search(queryNeedle, panes: [1, 2, 3]); control.readContext(pane: 1, row: 5)
        driver.step(now: now); driver.retire(); driver.retire()
        XCTAssertEqual(driver.outstandingCount, 0)
        XCTAssertNotNil(control.current.search?.issue); XCTAssertNotNil(control.current.context?.error)
        let calls = client.calls.count
        _ = control.search(queryNeedle, panes: [1]); driver.step(now: now)
        XCTAssertEqual(client.calls.count, calls)
        XCTAssertNotNil(control.current.search?.issue)
        XCTAssertTrue(control.current.search?.pending.isEmpty == true)
        control.readContext(pane: 1, row: 5)
        XCTAssertNotNil(control.current.context?.error); XCTAssertNil(control.takeContext())
    }

    func testPhoneSizesSurviveAcrossConnectionsPerMachineAndClearWhenRestored() throws {
        let suite = "frankenterm.tests.phoneSizes.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let desktop = TerminalMuxSize(rows: 50, cols: 180, pixelWidth: 1440, pixelHeight: 800, dpi: 144)
        let run = Data(repeating: 0x1c, count: 16), pane = phoneSizedPane(4)
        let identity = try paneIdentity(4), identities = [4: try paneIdentity(4), 9: try paneIdentity(9)]
        let first = TerminalMuxPhoneSizes(workspace: "w", machine: "ts1", defaults: defaults)
        first.set(pane: pane, incarnation: run, desktop: desktop, rows: 40, columns: 54, identity: identity)
        first.set(pane: phoneSizedPane(9), incarnation: run, desktop: desktop, rows: 40, columns: 54, identity: identities[9])
        first.remove(pane: 9)

        // A new owner/process must re-establish the exact current server and
        // pane before a persisted size can be handed to the transport.
        let next = TerminalMuxPhoneSizes(workspace: "w", machine: "ts1", defaults: defaults)
        XCTAssertEqual(next.records(matching: [pane, phoneSizedPane(9)], incarnation: run, identities: identities),
                       [4: .init(paneId: 4, tabId: 4, windowId: 0, incarnation: run, identity: identity,
                                 desktop: desktop, rows: 40, columns: 54)])
        XCTAssertTrue(TerminalMuxPhoneSizes(workspace: "w", machine: "ts2", defaults: defaults)
            .records(matching: [pane], incarnation: run, identities: identities).isEmpty)
        next.removeAll()
        XCTAssertTrue(first.records(matching: [pane], incarnation: run).isEmpty)

        let panes = (0..<(TerminalMuxPhoneSizes.maximumRecords + 10)).map { phoneSizedPane($0) }
        var allIdentities: [Int: TerminalMuxPaneIdentity] = [:]
        for pane in panes {
            let witness = try paneIdentity(pane.paneId); allIdentities[pane.paneId] = witness
            first.set(pane: pane, incarnation: run, desktop: desktop, rows: 40, columns: 54, identity: witness)
        }
        XCTAssertEqual(first.records(matching: panes, incarnation: run, identities: allIdentities).count,
                       TerminalMuxPhoneSizes.maximumRecords, "bounded")
    }

    func testPhoneSizesCannotRestoreIntoAReusedPaneAfterRestartOrWithoutRunIdentity() throws {
        let suite = "frankenterm.tests.phoneSizes.restart.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let desktop = TerminalMuxSize(rows: 50, cols: 180, pixelWidth: 1440, pixelHeight: 800, dpi: 144)
        let run = Data(repeating: 0x1c, count: 16), restarted = Data(repeating: 0x2d, count: 16)
        let pane = phoneSizedPane(4, tab: 2, window: 7)
        let identities = [4: try paneIdentity(4)]
        let ended = TerminalMuxPhoneSizes(workspace: "w", machine: "mac", defaults: defaults)
        ended.set(pane: pane, incarnation: run, desktop: desktop, rows: 40, columns: 54, identity: identities[4])
        let reconnect = TerminalMuxPhoneSizes(workspace: "w", machine: "mac", defaults: defaults)
        XCTAssertEqual(reconnect.records(matching: [pane], incarnation: run, identities: identities).count, 1)
        // Even every numeric ID and both dimensions can recur after restart.
        XCTAssertTrue(reconnect.records(matching: [pane], incarnation: restarted,
                                        identities: [4: try paneIdentity(4, run: restarted)]).isEmpty)
        XCTAssertTrue(reconnect.records(matching: [pane], incarnation: run,
                                        identities: [4: try paneIdentity(4, registration: 0x99)]).isEmpty)
        XCTAssertTrue(reconnect.records(matching: [pane], incarnation: run).isEmpty,
                      "a missing witness cannot inherit size authority from matching numbers")
        XCTAssertTrue(reconnect.records(matching: [pane], incarnation: nil).isEmpty)
        XCTAssertTrue(reconnect.records(matching: [pane], incarnation: Data()).isEmpty)
        XCTAssertTrue(reconnect.records(matching: [pane], incarnation: Data(repeating: 0, count: 16)).isEmpty)
        XCTAssertTrue(reconnect.records(matching: [pane], incarnation: Data(repeating: 1, count: 17)).isEmpty)
        XCTAssertEqual(reconnect.records(matching: [pane], incarnation: run, identities: identities).count, 1,
                       "a failed comparison does not mutate the retained record")
    }

    func testLegacyPhoneSizesNeverGrantAutomaticGeometryAuthority() throws {
        let suite = "frankenterm.tests.phoneSizes.legacy.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let desktop = TerminalMuxSize(rows: 50, cols: 180, pixelWidth: 1440, pixelHeight: 800, dpi: 144)
        let run = Data(repeating: 0x1c, count: 16)
        let pane = phoneSizedPane(4, tab: 2, window: 7), other = phoneSizedPane(9)
        let dropped = TerminalMuxPhoneSizes(workspace: "w", machine: "linux", defaults: defaults)
        dropped.set(pane: pane, incarnation: nil, desktop: desktop, rows: 40, columns: 54)

        let reconnect = TerminalMuxPhoneSizes(workspace: "w", machine: "linux", defaults: defaults)
        XCTAssertTrue(reconnect.records(matching: [pane, other], incarnation: nil).isEmpty)
        XCTAssertTrue(reconnect.candidates(matching: [pane, other], incarnation: nil).isEmpty)
        // An upgraded server restarted and names a run now: never the legacy record.
        XCTAssertTrue(reconnect.records(matching: [pane], incarnation: run).isEmpty)
        for changed in [phoneSizedPane(4, tab: 5, window: 7), phoneSizedPane(4, tab: 2, window: 8),
                        phoneSizedPane(4, tab: 2, window: 7, rows: 41),
                        phoneSizedPane(4, tab: 2, window: 7, columns: 55)] {
            XCTAssertTrue(reconnect.records(matching: [changed], incarnation: nil).isEmpty)
        }
        XCTAssertTrue(reconnect.records(matching: [pane, pane], incarnation: nil).isEmpty,
                      "an ambiguous inventory grants no resize authority")
        XCTAssertNotNil(defaults.data(forKey: "frankenterm.mux.phoneSizes.w.linux"),
                        "lack of proof must not silently erase retained recovery metadata")

        // A run-bound record and a legacy one for the same pane replace each other.
        let witness = try paneIdentity(4)
        reconnect.set(pane: pane, incarnation: run, desktop: desktop, rows: 40, columns: 54, identity: witness)
        XCTAssertTrue(reconnect.records(matching: [pane], incarnation: nil).isEmpty)
        XCTAssertEqual(reconnect.records(matching: [pane], incarnation: run, identities: [4: witness]).count, 1)
        reconnect.remove(pane: 4)
        XCTAssertTrue(reconnect.records(matching: [pane], incarnation: run).isEmpty)
    }

    func testPhoneSizesFollowExactMovedPanesButStillRequireCurrentDimensions() throws {
        let suite = "frankenterm.tests.phoneSizes.topology.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let desktop = TerminalMuxSize(rows: 50, cols: 180, pixelWidth: 1440, pixelHeight: 800, dpi: 144)
        let run = Data(repeating: 0x1c, count: 16), unchanged = phoneSizedPane(9)
        let identities = [4: try paneIdentity(4), 9: try paneIdentity(9)]
        let sizes = TerminalMuxPhoneSizes(workspace: "w", machine: "mac", defaults: defaults)
        for pane in [phoneSizedPane(4), unchanged] {
            sizes.set(pane: pane, incarnation: run, desktop: desktop, rows: 40, columns: 54, identity: identities[pane.paneId])
        }
        for moved in [phoneSizedPane(4, tab: 5), phoneSizedPane(4, window: 8)] {
            XCTAssertEqual(Set(sizes.records(matching: [moved, unchanged], incarnation: run, identities: identities).keys), [4, 9])
        }
        for changed in [phoneSizedPane(4, rows: 41), phoneSizedPane(4, columns: 55)] {
            XCTAssertEqual(Set(sizes.records(matching: [changed, unchanged], incarnation: run, identities: identities).keys), [9])
        }
        XCTAssertEqual(Set(sizes.records(matching: [unchanged], incarnation: run, identities: identities).keys), [9])
        XCTAssertTrue(sizes.records(matching: [phoneSizedPane(4), phoneSizedPane(4)], incarnation: run, identities: identities).isEmpty,
                      "an ambiguous inventory grants no resize authority")
    }

    func testPhoneSizesIgnoreLegacyAndMalformedPersistenceWithoutRewritingIt() throws {
        let suite = "frankenterm.tests.phoneSizes.malformed.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let key = "frankenterm.mux.phoneSizes.w.mac"
        let desktop = TerminalMuxSize(rows: 50, cols: 180, pixelWidth: 1440, pixelHeight: 800, dpi: 144)
        let run = Data(repeating: 0x1c, count: 16), pane = phoneSizedPane(4)
        let identity = try paneIdentity(4), identities = [4: try paneIdentity(4)]
        let sizes = TerminalMuxPhoneSizes(workspace: "w", machine: "mac", defaults: defaults)
        sizes.set(pane: pane, incarnation: run, desktop: desktop, rows: 40, columns: 54, identity: identity)
        let valid = try XCTUnwrap(defaults.data(forKey: key))
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: valid) as? [String: [String: Any]])
        let record = try XCTUnwrap(object["4"])
        var malformed: [Data] = [Data("not JSON".utf8),
            Data(repeating: 0x20, count: TerminalMuxPhoneSizes.maximumEncodedBytes + 1)]
        // The old dimensions-only format must never acquire a current run by
        // inference. A read leaves the original data available for inspection.
        var legacy = record
        for field in ["paneId", "tabId", "windowId", "incarnation"] { legacy[field] = nil }
        malformed.append(try JSONSerialization.data(withJSONObject: ["4": legacy]))
        for (field, value) in [("paneId", -1 as Any), ("tabId", -1 as Any), ("windowId", -1 as Any),
                               ("rows", 0 as Any), ("columns", 513 as Any),
                               ("incarnation", Data(repeating: 0, count: 16).base64EncodedString() as Any),
                               ("incarnation", Data(repeating: 1, count: 15).base64EncodedString() as Any)] {
            var bad = record; bad[field] = value
            malformed.append(try JSONSerialization.data(withJSONObject: ["4": bad]))
        }
        for dictionaryKey in ["04", "5", "-4"] {
            malformed.append(try JSONSerialization.data(withJSONObject: [dictionaryKey: record]))
        }
        var oversized: [String: [String: Any]] = [:]
        for index in 0...TerminalMuxPhoneSizes.maximumRecords {
            var copied = record; copied["paneId"] = index
            oversized[String(index)] = copied
        }
        malformed.append(try JSONSerialization.data(withJSONObject: oversized))
        for bytes in malformed {
            defaults.set(bytes, forKey: key)
            XCTAssertTrue(sizes.records(matching: [pane], incarnation: run, identities: identities).isEmpty)
            XCTAssertEqual(defaults.data(forKey: key), bytes, "read-only rejection preserves existing persistence")
        }
        defaults.set(valid, forKey: key)
        XCTAssertEqual(sizes.records(matching: [pane], incarnation: run, identities: identities).count, 1)
    }

    func testPhoneSizesNeverPersistInvalidRestorationAuthorityOrLendALegacyRecordToARun() throws {
        let suite = "frankenterm.tests.phoneSizes.admission.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let desktop = TerminalMuxSize(rows: 50, cols: 180, pixelWidth: 1440, pixelHeight: 800, dpi: 144)
        let invalidDesktop = TerminalMuxSize(rows: 0, cols: 180, pixelWidth: 1440, pixelHeight: 800, dpi: 144)
        let run = Data(repeating: 0x1c, count: 16), pane = phoneSizedPane(4), other = phoneSizedPane(9)
        let identities = [4: try paneIdentity(4), 9: try paneIdentity(9)]
        let sizes = TerminalMuxPhoneSizes(workspace: "w", machine: "mac", defaults: defaults)
        sizes.set(pane: other, incarnation: run, desktop: desktop, rows: 40, columns: 54, identity: identities[9])
        for identity in [nil, Data(), Data(repeating: 0, count: 16), Data(repeating: 0, count: 17)] as [Data?] {
            sizes.set(pane: pane, incarnation: run, desktop: desktop, rows: 40, columns: 54, identity: identities[4])
            sizes.set(pane: pane, incarnation: identity, desktop: desktop, rows: 40, columns: 54)
            XCTAssertEqual(Set(sizes.records(matching: [pane, other], incarnation: run, identities: identities).keys), [9])
            XCTAssertTrue(sizes.records(matching: [pane], incarnation: nil).isEmpty,
                          "a legacy or malformed record cannot infer exact authority")
        }
        sizes.set(pane: pane, incarnation: run, desktop: invalidDesktop, rows: 40, columns: 54)
        XCTAssertEqual(Set(sizes.records(matching: [pane, other], incarnation: run, identities: identities).keys), [9])
        sizes.set(pane: pane, incarnation: run, desktop: desktop, rows: 0, columns: 54)
        XCTAssertEqual(Set(sizes.records(matching: [pane, other], incarnation: run, identities: identities).keys), [9])
    }

    func testANewConnectionComesBackToTheShownPaneAndOtherwiseOpensTheActivePane() throws {
        let suite = "frankenterm.tests.shownPane.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        func pane(_ id: Int, tab: Int, active: Bool = false) -> TerminalMuxPane {
            TerminalMuxPane(paneId: id, tabId: tab, windowId: 0, tabTitle: "", title: "p\(id)", workspace: "default",
                            workingDir: nil, size: .init(rows: 24, cols: 80), isActive: active, isZoomed: false)
        }
        let listed = [pane(1, tab: 0, active: true), pane(4, tab: 2), pane(7, tab: 3)]
        let run = Data(repeating: 0x1c, count: 16), identity = try paneIdentity(4)
        let identities = [4: identity]
        let first = TerminalMuxShownPane(workspace: "w", machine: "ts1", defaults: defaults)
        // Nothing remembered: the desktop's active pane.
        XCTAssertEqual(first.choose(from: listed, incarnation: nil), listed[0])
        first.set(listed[1], incarnation: run, identity: identity)

        // The next connection to the same machine comes back to it.
        let next = TerminalMuxShownPane(workspace: "w", machine: "ts1", defaults: defaults)
        XCTAssertEqual(next.record, .init(listed[1], incarnation: run, identity: identity))
        XCTAssertEqual(next.choose(from: listed, incarnation: run, identities: identities), listed[1])
        XCTAssertNil(TerminalMuxShownPane(workspace: "w", machine: "ts2", defaults: defaults).record)

        // Its verified identity finds it under another tab.
        let moved = pane(4, tab: 9)
        XCTAssertEqual(next.choose(from: [listed[0], moved, listed[2]], incarnation: run, identities: identities), moved)
        // Gone, or its number now names another pane: the active pane, never none.
        XCTAssertEqual(next.choose(from: [listed[0], listed[2]], incarnation: run, identities: identities), listed[0])
        XCTAssertEqual(next.choose(from: listed, incarnation: run,
                                   identities: [4: try paneIdentity(4, registration: 0x99)]), listed[0])
        // Not yet identified on this connection: its number on the same run.
        XCTAssertEqual(next.choose(from: listed, incarnation: run), listed[1])
        XCTAssertEqual(next.choose(from: [listed[2], listed[1]], incarnation: run), listed[1])
        // Without an active pane, the first.
        XCTAssertEqual(next.choose(from: [listed[2], pane(8, tab: 5)], incarnation: run), listed[2])
        XCTAssertNil(next.choose(from: [], incarnation: nil))
        // A pane that closed while shown is forgotten.
        next.set(nil, incarnation: nil)
        XCTAssertNil(first.record)
        XCTAssertEqual(first.choose(from: [listed[2], listed[0]], incarnation: nil), listed[0])

        let control = TerminalMuxControl()
        XCTAssertNil(control.current.notice)
        control.recordNotice("The pane you were viewing closed while you were away.")
        XCTAssertEqual(control.current.notice, "The pane you were viewing closed while you were away.")
    }

    func testUnconfirmedInputMarkNeverKeepsTheNextConnectionFromOpeningAPane() throws {
        let suite = "frankenterm.tests.unconfirmedInput.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        func pane(_ id: Int, tab: Int) -> TerminalMuxPane {
            TerminalMuxPane(paneId: id, tabId: tab, windowId: 0, tabTitle: "", title: "p\(id)", workspace: "default",
                            workingDir: nil, size: .init(rows: 24, cols: 80), isActive: id == 1, isZoomed: false)
        }
        let listed = [pane(1, tab: 0), pane(4, tab: 2)]
        let run = Data(repeating: 0x1c, count: 16), identity = try paneIdentity(4), identities = [4: try paneIdentity(4)]
        let ending = TerminalMuxShownPane(workspace: "w", machine: "ts1", defaults: defaults)
        // Nothing remembered: nothing to mark.
        ending.markInputUnconfirmed()
        XCTAssertNil(ending.record)
        ending.set(listed[1], incarnation: run, identity: identity)
        XCTAssertEqual(ending.record?.inputUnconfirmed, false)
        ending.markInputUnconfirmed()

        // The next connection still comes back to that pane, or opens the
        // active one, whatever the last connection's input did; showing a
        // pane clears the mark.
        let next = TerminalMuxShownPane(workspace: "w", machine: "ts1", defaults: defaults)
        XCTAssertEqual(next.record?.inputUnconfirmed, true)
        XCTAssertEqual(next.choose(from: listed, incarnation: run, identities: identities), listed[1])
        XCTAssertEqual(next.choose(from: [listed[0]], incarnation: run, identities: identities), listed[0])
        XCTAssertEqual(next.choose(from: listed, incarnation: run), listed[1])
        next.set(listed[1], incarnation: run, identity: identity)
        XCTAssertEqual(TerminalMuxShownPane(workspace: "w", machine: "ts1", defaults: defaults).record?.inputUnconfirmed, false)
    }

    func testAPaneShownBeforeTheServerRestartedIsNotTheOneUnderItsNumbersNow() throws {
        let suite = "frankenterm.tests.restartedMux.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        func pane(_ id: Int) -> TerminalMuxPane {
            TerminalMuxPane(paneId: id, tabId: id, windowId: 0, tabTitle: "", title: "p\(id)", workspace: "default",
                            workingDir: nil, size: .init(rows: 24, cols: 80), isActive: id == 0, isZoomed: false)
        }
        let listed = [pane(0), pane(1)]
        let run = Data(repeating: 0x1c, count: 16), restarted = Data(repeating: 0x2d, count: 16)
        let identity = try paneIdentity(1), identities = [1: try paneIdentity(1)]
        let shown = TerminalMuxShownPane(workspace: "w", machine: "mac", defaults: defaults)
        shown.set(listed[1], incarnation: run, identity: identity)
        shown.markInputUnconfirmed()
        XCTAssertEqual(shown.record?.incarnation, run, "marking input keeps the run")

        // The same run: the same pane.
        XCTAssertEqual(shown.choose(from: listed, incarnation: run, identities: identities), listed[1])
        // Another run reuses the numbers, and can restore the same durable
        // UUID, for unrelated panes: the restarted server's active pane.
        XCTAssertEqual(shown.choose(from: listed, incarnation: restarted,
                                   identities: [1: try paneIdentity(1, run: restarted)]), listed[0])
        XCTAssertEqual(shown.choose(from: listed, incarnation: restarted), listed[0])
        // A server that does not name its run: the number is all there is.
        XCTAssertEqual(shown.choose(from: listed, incarnation: nil), listed[1])
        shown.set(listed[1], incarnation: nil)
        XCTAssertEqual(shown.choose(from: listed, incarnation: restarted), listed[1])
        // A record kept before runs were named reads as not saying.
        defaults.set(Data(#"{"paneId":1,"tabId":1,"windowId":0,"inputUnconfirmed":false}"#.utf8),
                     forKey: "frankenterm.mux.shownPane.w.mac")
        XCTAssertEqual(shown.record, .init(listed[1], incarnation: nil))
        XCTAssertEqual(shown.choose(from: listed, incarnation: restarted, identities: identities), listed[1])
    }

    func testMalformedSavedPaneCannotBecomeAFirstConnectionOrGrantResumeAuthority() throws {
        let suite = "frankenterm.tests.malformedShownPane.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let key = "frankenterm.mux.shownPane.w.mac"
        let shown = TerminalMuxShownPane(workspace: "w", machine: "mac", defaults: defaults)
        let pane = queryPane(1), run = Data(repeating: 0x1c, count: 16), identity = try paneIdentity(1)
        shown.set(pane, incarnation: run, identity: identity)
        let valid = try XCTUnwrap(defaults.data(forKey: key))
        var malformed = [Data("not JSON".utf8), Data(repeating: 0x20, count: 4097)]
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: valid) as? [String: Any])
        for field in ["incarnation", "durablePaneID", "registration"] {
            var bad = object
            var witness = try XCTUnwrap(bad["identity"] as? [String: Any])
            witness[field] = Data(repeating: 0, count: 16).base64EncodedString()
            bad["identity"] = witness
            malformed.append(try JSONSerialization.data(withJSONObject: bad))
        }
        // A malformed record is no record: the first connection's default
        // (the active pane), and choosing never rewrites what is stored.
        let other = queryPane(2)
        for bytes in malformed {
            defaults.set(bytes, forKey: key)
            XCTAssertNil(shown.record)
            XCTAssertEqual(shown.choose(from: [other, pane], incarnation: run, identities: [1: identity]), pane)
            XCTAssertEqual(defaults.data(forKey: key), bytes)
        }
        shown.set(nil, incarnation: nil)
        XCTAssertNil(defaults.object(forKey: key))
        XCTAssertEqual(shown.choose(from: [pane], incarnation: run), pane)
    }

    func testAnAttachedSessionsFailureReasonReachesTheScreenBounded() {
        let control = TerminalMuxControl()
        final class Seen: @unchecked Sendable { let lock = NSLock(); var failures: [String?] = [] }
        let seen = Seen()
        control.observe { state in seen.lock.withLock { seen.failures.append(state.failure) } }
        XCTAssertNil(control.current.failure)
        control.recordFailure("malformed mux frame: a pane size no terminal has")
        XCTAssertEqual(control.current.failure, "malformed mux frame: a pane size no terminal has")
        XCTAssertEqual(seen.lock.withLock { seen.failures.last }, "malformed mux frame: a pane size no terminal has")
        control.recordFailure(String(repeating: "x", count: 4096))
        XCTAssertEqual(control.current.failure, "The server reported an oversized error message.")
    }

    func testUnconfirmedInputIsStateTheScreenReadsNotANoticeAndIsToldOnce() {
        let control = TerminalMuxControl()
        final class Seen: @unchecked Sendable { let lock = NSLock(); var states: [TerminalMuxControl.State] = [] }
        let seen = Seen()
        control.observe { state in seen.lock.withLock { seen.states.append(state) } }
        let before = seen.lock.withLock { seen.states.count }
        XCTAssertFalse(control.current.inputUnconfirmed)
        control.recordInputUnconfirmed()
        control.recordInputUnconfirmed()
        XCTAssertTrue(control.current.inputUnconfirmed)
        XCTAssertNil(control.current.notice, "the screen's delivery notice says it, not a second notice")
        XCTAssertEqual(seen.lock.withLock { seen.states.count }, before + 1, "a repeat changes nothing")
    }
}

final class TerminalMuxNavigationRequestTests: XCTestCase {
    private func pane(_ id: Int) -> TerminalMuxPane {
        .init(paneId: id, tabId: 4, windowId: 2, tabTitle: "work", title: "pane-\(id)", workspace: "default",
              workingDir: nil, size: .init(rows: 24, cols: 80), isActive: id == 10, isZoomed: false)
    }
    private func fixture() throws -> TerminalMuxControl {
        let control = TerminalMuxControl()
        try control.inputRouting.replaceInventory([10, 20, 30])
        let selected = try control.inputRouting.select(pane: 10)
        control.inputRouting.didApplyOutput(selected)
        control.publish(panes: [10, 20, 30].map(pane), shown: 10)
        control.setVisible(true)
        return control
    }

    /// A pane chosen after New Tab keeps that request's tab in the background
    /// while the choice can still land and after it lands. Its new listing
    /// cannot undo an exact choice; removing that chosen pane can. Each New
    /// Tab starts afresh.
    func testAPaneChosenAfterNewTabHoldsTheTabBackOnlyWhileItCanLand() throws {
        let control = try fixture()
        control.enableShellCreation(incarnation: Data(repeating: 0x32, count: 16))
        XCTAssertFalse(control.paneChosenSinceShellCreation)
        try control.requestShellCreation(control.prepareShellCreation(workspace: "default"))
        XCTAssertFalse(control.paneChosenSinceShellCreation, "New Tab alone shows its tab")
        let choice = try control.inputRouting.navigation(pane: 20)
        control.notePaneChoice(choice)
        XCTAssertTrue(control.paneChosenSinceShellCreation, "a choice in its handoff holds the tab back")
        let creation = try XCTUnwrap(control.takeShellCreation())
        control.shellCreationAdmitted(creation.id, request: 7)
        XCTAssertTrue(control.finishShellCreation(request: 7, outcome: .created(pane: 40, tab: 4, window: 1)))
        XCTAssertTrue(control.paneChosenSinceShellCreation, "creation finishing does not undo the choice")
        try control.request(choice)
        XCTAssertEqual(control.takeRequest(), 20)
        try control.inputRouting.replaceInventory([10, 20, 30, 40])
        XCTAssertTrue(control.paneChosenSinceShellCreation, "a choice the transport took holds after the listing")

        try control.requestShellCreation(control.prepareShellCreation(workspace: "default"))
        XCTAssertFalse(control.paneChosenSinceShellCreation, "the next New Tab shows its own tab")
        control.notePaneChoice(try control.inputRouting.navigation(pane: 30))
        XCTAssertTrue(control.paneChosenSinceShellCreation)
        try control.inputRouting.replaceInventory([10, 20, 30, 40, 50])
        XCTAssertTrue(control.paneChosenSinceShellCreation, "the new tab's listing cannot override a pending exact choice")
        control.inputRouting.remove(pane: 30)
        XCTAssertFalse(control.paneChosenSinceShellCreation, "a removed choice gives way to the new tab")
        try control.inputRouting.replaceInventory([10, 20, 30, 40, 50])
        XCTAssertFalse(control.paneChosenSinceShellCreation, "reuse of the removed number does not revive the choice")
    }

    func testNewTabListingKeepsAnExplicitChoiceThroughoutItsKeyboardHandoff() throws {
        let control = try fixture()
        control.enableShellCreation(incarnation: Data(repeating: 0x32, count: 16))
        try control.requestShellCreation(control.prepareShellCreation(workspace: "default"))
        let creation = try XCTUnwrap(control.takeShellCreation())
        control.shellCreationAdmitted(creation.id, request: 7)
        let choice = try control.inputRouting.navigation(pane: 20)
        control.notePaneChoice(choice)
        XCTAssertTrue(control.finishShellCreation(request: 7, outcome: .created(pane: 40, tab: 4, window: 1)))
        try control.inputRouting.replaceInventory([10, 20, 30, 40])
        control.publish(panes: [10, 20, 30, 40].map(pane), shown: 10)
        XCTAssertTrue(control.paneChosenSinceShellCreation)
        XCTAssertEqual(control.current.shown, 10, "the handoff has not completed")
        try control.request(choice)
        XCTAssertEqual(control.takeRequest(), 20)
        XCTAssertTrue(control.paneChosenSinceShellCreation)
        XCTAssertNil(control.current.rejectedNavigation)
    }

    /// A choice whose keyboard handoff failed never reached the transport. It
    /// must stop holding the New Tab's tab back, but abandoning an older plan
    /// cannot erase a newer pending choice or one the transport took.
    func testAbandonedChoiceGivesWayToTheNewTabButNeverClearsANewerOne() throws {
        let control = try fixture()
        control.enableShellCreation(incarnation: Data(repeating: 0x32, count: 16))
        try control.requestShellCreation(control.prepareShellCreation(workspace: "default"))
        let failed = try control.inputRouting.navigation(pane: 20)
        control.notePaneChoice(failed)
        try control.inputRouting.replaceInventory([10, 20, 30, 40])
        XCTAssertTrue(control.paneChosenSinceShellCreation, "the precondition this guards")
        control.abandonPaneChoice(failed)
        XCTAssertFalse(control.paneChosenSinceShellCreation, "a failed switch gives way to the new tab")

        let newer = try control.inputRouting.navigation(pane: 30)
        control.notePaneChoice(newer)
        control.abandonPaneChoice(failed)
        XCTAssertTrue(control.paneChosenSinceShellCreation, "an older failure cannot clear a newer choice")
        try control.request(newer)
        XCTAssertEqual(control.takeRequest(), 30)
        control.abandonPaneChoice(newer)
        XCTAssertTrue(control.paneChosenSinceShellCreation, "a choice the transport took stays taken")
    }

    func testExactQueuedChoiceSurvivesOtherPaneRemovalReorderAndRetitle() throws {
        let control = try fixture()
        let choice = try control.inputRouting.navigation(pane: 20)
        try control.request(choice)
        try control.inputRouting.replaceInventory([30, 20, 10, 40])
        control.publish(panes: [30, 20, 10, 40].map(pane), shown: 10)
        control.retitle(pane: 20, title: "finished build")
        control.inputRouting.remove(pane: 30); control.remove(pane: 30)
        XCTAssertEqual(control.takeRequest(), 20)
        XCTAssertNil(control.current.rejectedNavigation)
        XCTAssertEqual(control.inputRouting.current.destination?.paneID, 10,
                       "only the transport's later select changes the displayed visit")
    }

    func testQueuedRequestKeepsExactCandidateAndDoesNotSelectItEarly() throws {
        let control = try fixture()
        let plan = try XCTUnwrap(control.inputRouting.navigation(forward: true))
        try control.request(plan)
        XCTAssertEqual(control.current.shown, 10)
        XCTAssertEqual(control.inputRouting.current.destination?.paneID, 10)
        XCTAssertTrue(control.inputRouting.current.ready)
        XCTAssertEqual(control.takeRequest(), 20)
        XCTAssertNil(control.takeRequest())
        XCTAssertNil(control.current.rejectedNavigation)
    }

    func testReorderAfterQueueRejectsInsteadOfAcquiringANewNeighbour() throws {
        let control = try fixture()
        let plan = try XCTUnwrap(control.inputRouting.navigation(forward: true))
        try control.request(plan)
        try control.inputRouting.replaceInventory([10, 30, 20])
        control.publish(panes: [10, 30, 20].map(pane), shown: 10)
        XCTAssertNil(control.takeRequest())
        XCTAssertEqual(control.current.rejectedNavigation, plan)
        XCTAssertEqual(control.current.shown, 10)
        try control.inputRouting.replaceInventory([10, 20, 30])
        XCTAssertThrowsError(try control.request(plan))
        XCTAssertNil(control.takeRequest())
    }

    func testRemovalRejectsExactWaitingRequestAndReuseDoesNotRestoreIt() throws {
        let control = try fixture()
        let plan = try control.inputRouting.navigation(pane: 20)
        try control.request(plan)
        control.inputRouting.remove(pane: 20); control.remove(pane: 20)
        XCTAssertEqual(control.current.rejectedNavigation, plan)
        XCTAssertNil(control.takeRequest())
        try control.inputRouting.replaceInventory([10, 20, 30])
        control.publish(panes: [10, 20, 30].map(pane), shown: 10)
        XCTAssertThrowsError(try control.request(plan))
        XCTAssertNil(control.takeRequest())
        let fresh = try control.inputRouting.navigation(pane: 20)
        try control.request(fresh)
        XCTAssertNil(control.current.rejectedNavigation)
        XCTAssertEqual(control.takeRequest(), 20)
    }

    func testSourceRoundTripBeforeTransportConsumeExpiresPlan() throws {
        let control = try fixture()
        let plan = try control.inputRouting.navigation(pane: 20)
        try control.request(plan)
        try control.inputRouting.select(pane: 30)
        try control.inputRouting.select(pane: 10)
        XCTAssertNil(control.takeRequest())
        XCTAssertEqual(control.current.rejectedNavigation, plan)
    }

    func testInvalidAndForeignRequestsCannotOverwriteAnAlreadyQueuedCandidate() throws {
        let control = try fixture(), other = try fixture()
        let intended = try control.inputRouting.navigation(pane: 20)
        try control.request(intended)
        let foreign = try other.inputRouting.navigation(pane: 30)
        XCTAssertThrowsError(try control.request(foreign))
        control.request(pane: -1)
        XCTAssertEqual(control.takeRequest(), 20)
        XCTAssertNil(control.current.rejectedNavigation)
    }

    func testHideRevokesQueuedGestureAndShowDoesNotReplayIt() throws {
        let control = try fixture()
        let plan = try control.inputRouting.navigation(pane: 20)
        try control.request(plan)
        control.setVisible(false)
        XCTAssertEqual(control.current.rejectedNavigation, plan)
        XCTAssertNil(control.takeRequest())
        XCTAssertThrowsError(try control.request(plan))
        control.setVisible(true)
        XCTAssertNil(control.takeRequest())
        try control.request(control.inputRouting.navigation(pane: 30))
        XCTAssertEqual(control.takeRequest(), 30)
    }

    func testConnectionEndRevokesPendingAndFutureRequests() throws {
        let control = try fixture()
        let plan = try control.inputRouting.navigation(pane: 20)
        try control.request(plan)
        control.endQueries()
        XCTAssertEqual(control.current.rejectedNavigation, plan)
        XCTAssertFalse(control.acceptsViewportResize)
        XCTAssertNil(control.takeRequest())
        XCTAssertThrowsError(try control.request(plan))
        control.request(pane: 30)
        XCTAssertNil(control.takeRequest())
    }

    func testReentrantObserverCanHideBeforeWakeWithoutDeadlockOrResurrection() throws {
        final class Count: @unchecked Sendable {
            let lock = NSLock()
            var calls = 0
        }
        let control = try fixture(), count = Count()
        let plan = try control.inputRouting.navigation(pane: 20)
        control.setWaker { count.lock.withLock { count.calls += 1 } }
        let revision = control.current.revision
        // The initial observation reads state only. A new queued publication
        // reenters hiding after the control released its critical section.
        control.observe { state in
            if state.revision != revision, state.visible { control.setVisible(false) }
        }
        try control.request(plan)
        XCTAssertFalse(control.current.visible)
        XCTAssertEqual(control.current.rejectedNavigation, plan)
        XCTAssertNil(control.takeRequest())
        XCTAssertGreaterThanOrEqual(count.lock.withLock { count.calls }, 1)
    }

    func testReentrantRejectionObserverCanQueueFreshPlanWithoutOldTakeErasingIt() throws {
        let control = try fixture()
        let old = try XCTUnwrap(control.inputRouting.navigation(forward: true))
        try control.request(old)
        try control.inputRouting.replaceInventory([10, 30, 20])
        let fresh = try control.inputRouting.navigation(pane: 30)
        control.observe { state in
            if state.rejectedNavigation == old { try? control.request(fresh) }
        }
        XCTAssertNil(control.takeRequest())
        XCTAssertEqual(control.takeRequest(), 30)
        XCTAssertNil(control.takeRequest())
        XCTAssertNil(control.current.rejectedNavigation)
    }

    func testMetadataRefreshDoesNotCancelCapturedCandidate() throws {
        let control = try fixture()
        let plan = try control.inputRouting.navigation(pane: 20)
        try control.request(plan)
        for index in 0..<100 {
            try control.inputRouting.replaceInventory([10, 20, 30])
            control.publish(panes: [10, 20, 30].map(pane), shown: 10)
            control.retitle(pane: 20, title: "new-title-\(index)")
            control.setMouseGrabbed(index % 2 == 0)
        }
        XCTAssertEqual(control.takeRequest(), 20)
        XCTAssertNil(control.current.rejectedNavigation)
    }

    func testQueuedNavigationCancelsOnlyUnsentPointers() throws {
        let control = try fixture(), source = try control.inputRouting.capture()
        control.setMouseGrabbed(true)
        try control.click(column: 1, row: 1, destination: source)
        XCTAssertEqual(control.inputRouting.pendingPointerCount, 1)
        let plan = try control.inputRouting.navigation(pane: 20)
        try control.request(plan)
        XCTAssertEqual(control.inputRouting.pendingPointerCount, 0)
        XCTAssertThrowsError(try control.click(column: 1, row: 1, destination: source))
        XCTAssertNoThrow(try control.inputRouting.validateDelivery(source))
        XCTAssertEqual(control.takeRequest(), 20)
    }

    func testTenThousandReplacementsRetainOnlyTheLatestExactTarget() throws {
        let control = try fixture()
        for index in 0..<10_000 {
            try control.request(control.inputRouting.navigation(pane: index % 2 == 0 ? 20 : 30))
        }
        XCTAssertEqual(control.takeRequest(), 30)
        XCTAssertNil(control.takeRequest())
        XCTAssertEqual(control.current.shown, 10)
    }

    @MainActor
    func testOutputOffScreenIsUnreadUntilShownAndARedrawJustAfterLeavingIsNot() async throws {
        let control = TerminalMuxControl(settle: .milliseconds(200))
        final class Flips: @unchecked Sendable { let lock = NSLock(); var values: [Bool] = [] }
        let flips = Flips()
        control.observeUnread { value in flips.lock.withLock { flips.values.append(value) } }
        control.publish(panes: [queryPane(1), queryPane(2), queryPane(3)], shown: 1)
        control.setVisible(true)
        control.noteActivity(pane: 1)
        XCTAssertEqual(control.current.unread, [], "the pane on screen is read as it comes")
        control.noteActivity(pane: 2)
        control.noteActivity(pane: 9)
        XCTAssertEqual(control.current.unread, [2], "a pane not listed is ignored")
        control.noteActivity(pane: 3)
        XCTAssertEqual(control.current.unread, [2, 3])

        // Pane 1 leaves the screen: its redraw at its own size is not news.
        control.publish(shown: 2)
        XCTAssertEqual(control.current.unread, [3], "the pane put on screen is read")
        control.noteActivity(pane: 1)
        XCTAssertEqual(control.current.unread, [3])
        try await Task.sleep(for: .milliseconds(300))
        control.noteActivity(pane: 1)
        XCTAssertEqual(control.current.unread, [1, 3])

        // The machine leaves the screen: its shown pane settles the same way.
        control.setVisible(false)
        control.noteActivity(pane: 2)
        XCTAssertEqual(control.current.unread, [1, 3])
        try await Task.sleep(for: .milliseconds(300))
        control.noteActivity(pane: 2)
        XCTAssertEqual(control.current.unread, [1, 2, 3])
        control.setVisible(true)
        XCTAssertEqual(control.current.unread, [1, 3], "back on screen, its shown pane is read")

        control.remove(pane: 3)
        XCTAssertEqual(control.current.unread, [1])
        control.publish(panes: [queryPane(1), queryPane(2)], shown: 1)
        XCTAssertEqual(control.current.unread, [])
        XCTAssertEqual(flips.lock.withLock { flips.values }, [false, true, false],
                       "the off-screen signal changes only when the first pane turns unread and the last is read")
    }

    func testAPaneWaitsForItsBusyServerUntilItAnswersOrLeaves() {
        let control = TerminalMuxControl()
        final class Revisions: @unchecked Sendable { let lock = NSLock(); var count = 0 }
        let revisions = Revisions()
        control.publish(panes: [queryPane(1), queryPane(2), queryPane(3)], shown: 1)
        control.observe { _ in revisions.lock.withLock { revisions.count += 1 } }
        control.setWaiting(pane: 1, true)
        control.setWaiting(pane: 9, true)
        XCTAssertEqual(control.current.waiting, [1], "a pane not listed is ignored")
        let changed = revisions.lock.withLock { revisions.count }
        control.setWaiting(pane: 1, true)
        control.setWaiting(pane: 2, false)
        XCTAssertEqual(revisions.lock.withLock { revisions.count }, changed, "no change, no new state")
        control.setWaiting(pane: 1, false)
        XCTAssertEqual(control.current.waiting, [], "its server answered")

        control.setWaiting(pane: 2, true)
        control.setWaiting(pane: 3, true)
        control.remove(pane: 3)
        XCTAssertEqual(control.current.waiting, [2], "a closed pane is not waiting")
        control.publish(panes: [queryPane(1)], shown: 1)
        XCTAssertEqual(control.current.waiting, [], "nor is one the new list leaves out")
    }
}
