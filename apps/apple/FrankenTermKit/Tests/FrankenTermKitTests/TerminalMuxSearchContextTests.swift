import XCTest
@testable import FrankenTermKit

final class TerminalMuxSearchContextTests: XCTestCase {
    func testLeadingBlankRowsKeepTheMatchAnchoredToItsFirstRow() throws {
        let match = TerminalMuxSearchMatch(row: 7, startColumn: 0, endRow: 9, endColumn: 2,
            text: "\n\n界x", textStart: 0, textEnd: 5)
        let rows: [TerminalMuxContextLine] = [
            .init(row: 7, text: ""), .init(row: 8, text: ""), .init(row: 9, text: "界x")
        ]
        XCTAssertTrue(match.isPresent(in: rows))
        XCTAssertFalse(match.isPresent(in: Array(rows.dropFirst())))
        XCTAssertEqual(match.text[try XCTUnwrap(match.matchedRange)], "\n\n界")
    }

    func testOnlyTheCompleteOriginalRowsCanIdentifyTheMatch() {
        let match = TerminalMuxSearchMatch(row: 9, startColumn: 1, endRow: 11, endColumn: 2,
                                           text: "α\n\n終")
        let rows: [TerminalMuxContextLine] = [
            .init(row: 8, text: "before"), .init(row: 9, text: "α"),
            .init(row: 10, text: ""), .init(row: 11, text: "終"), .init(row: 12, text: "after")
        ]
        XCTAssertTrue(match.isPresent(in: rows))
        XCTAssertFalse(match.isPresent(in: Array(rows.dropLast(2))))
        XCTAssertFalse(match.isPresent(in: rows.filter { $0.row != 10 }))
        XCTAssertFalse(match.isPresent(in: rows.map { $0.row == 11 ? .init(row: 11, text: "changed") : $0 }))
    }

    func testContextWindowKeepsTheWholeMatchInsideTheWireLimit() {
        func window(_ row: Int64, _ end: Int64) -> (before: Int, after: Int)? {
            TerminalMuxSearchMatch(row: row, startColumn: 0, endRow: end,
                                   endColumn: 1, text: "").contextWindow
        }
        XCTAssertEqual(window(100, 120)?.before, 12)
        XCTAssertEqual(window(100, 120)?.after, 32)
        XCTAssertEqual(window(2, 2)?.before, 2)
        XCTAssertEqual(window(100, 355)?.before, 0)
        XCTAssertEqual(window(100, 355)?.after, 255)
        XCTAssertNil(window(100, 356))
        XCTAssertEqual(window(Int64.max - 2, Int64.max - 1)?.after, 1)
        XCTAssertNil(window(0, Int64.max))
        XCTAssertNil(window(-1, 4))
        XCTAssertNil(window(5, 4))
    }

    func testLeavingOldContextPreservesTheReplacementReadersPendingRequest() throws {
        let control = TerminalMuxControl()
        let pane = TerminalMuxPane(paneId: 1, tabId: 1, windowId: 1, tabTitle: "", title: "",
            workspace: "default", workingDir: nil, size: .init(rows: 24, cols: 80),
            isActive: true, isZoomed: false)
        try control.inputRouting.replaceInventory([1])
        control.publish(panes: [pane], shown: 1)
        let query = TerminalMuxControl.SearchQuery(text: "x", caseSensitive: true, regex: false)
        let searchID = control.search(query, panes: [1])
        let match = TerminalMuxSearchMatch(row: 5, startColumn: 0, endRow: 25,
            endColumn: 1, text: Array(repeating: "x", count: 21).joined(separator: "\n"))
        control.deliver(search: searchID, pane: 1, results: .init(search: 1, matches: [match],
            searchedRows: 100, error: nil))
        let first = try XCTUnwrap(control.readContext(for: match, pane: 1, searchID: searchID))
        let second = try XCTUnwrap(control.readContext(for: match, pane: 1, searchID: searchID))
        control.clearContext(first)
        XCTAssertEqual(control.current.context?.id, second)
        let pending = try XCTUnwrap(control.takeContext())
        XCTAssertEqual(pending.id, second)
        XCTAssertEqual(pending.first, 0)
        XCTAssertEqual(pending.count, 38)
        control.clearContext(second)
        XCTAssertNil(control.current.context)
    }

    func testReflowOrDifferentCellTextAtTheSameCoordinatesCannotReplaceCapturedOutput() {
        let match = TerminalMuxSearchMatch(row: 42, startColumn: 0, endRow: 42, endColumn: 1, text: "é")
        XCTAssertTrue(match.isPresent(in: [.init(row: 42, text: "é")]))
        XCTAssertFalse(match.isPresent(in: [.init(row: 41, text: "é")]))
        XCTAssertFalse(match.isPresent(in: [.init(row: 42, text: "e\u{301}")]))
        XCTAssertFalse(match.isPresent(in: []))
    }
}
