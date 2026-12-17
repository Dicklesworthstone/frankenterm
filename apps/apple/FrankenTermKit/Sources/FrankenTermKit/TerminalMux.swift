import Foundation

/// One pane of a machine's FrankenTerm mux, as its server lists it: the same
/// panes the desktop app shows, in the server's order.
public struct TerminalMuxPane: Decodable, Equatable, Sendable, Identifiable {
    public struct Size: Decodable, Equatable, Sendable {
        public let rows: Int, cols: Int
        public init(rows: Int, cols: Int) { self.rows = rows; self.cols = cols }
    }
    public let paneId: Int, tabId: Int, windowId: Int
    public let tabTitle: String, title: String, workspace: String
    public let workingDir: String?
    public let size: Size
    public let isActive: Bool, isZoomed: Bool
    public var id: Int { paneId }

    public init(paneId: Int, tabId: Int, windowId: Int, tabTitle: String, title: String, workspace: String,
                workingDir: String?, size: Size, isActive: Bool, isZoomed: Bool) {
        self.paneId = paneId; self.tabId = tabId; self.windowId = windowId; self.tabTitle = tabTitle
        self.title = title; self.workspace = workspace; self.workingDir = workingDir; self.size = size
        self.isActive = isActive; self.isZoomed = isZoomed
    }

    /// A short label for a pane switcher: the program's title, else the
    /// last component of its working directory.
    public var label: String {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty { return trimmed }
        if let dir = workingDir, let last = URL(string: dir)?.lastPathComponent, !last.isEmpty { return last }
        return "Pane \(paneId)"
    }
}

/// One scrollback match: from `startColumn` of `row` to `endColumn` of
/// `endRow` (cells), with the text of the rows it spans.
public struct TerminalMuxSearchMatch: Decodable, Equatable, Sendable, Identifiable {
    public let row: Int64, startColumn: Int, endRow: Int64, endColumn: Int
    public let text: String
    /// Where the match is in `text`, as UTF-8 offsets the client computed
    /// from the rows' cells (so wide characters before it do not shift it).
    public let textStart: Int?, textEnd: Int?
    public var id: String { "\(row):\(startColumn):\(endRow):\(endColumn)" }

    public init(row: Int64, startColumn: Int, endRow: Int64, endColumn: Int, text: String,
                textStart: Int? = nil, textEnd: Int? = nil) {
        self.row = row; self.startColumn = startColumn; self.endRow = endRow; self.endColumn = endColumn
        self.text = text; self.textStart = textStart; self.textEnd = textEnd
    }

    /// Search and context are separate reads of mutable scrollback. A stable
    /// row number alone cannot prove that the context still depicts the hit.
    public func isPresent(in lines: [TerminalMuxContextLine]) -> Bool {
        guard row >= 0, endRow >= row else { return false }
        let captured = text.components(separatedBy: "\n")
        guard endRow - row == Int64(captured.count - 1),
              let first = lines.firstIndex(where: { $0.row == row }),
              captured.count <= lines.count - first else { return false }
        for (offset, expected) in captured.enumerated() {
            let line = lines[first + offset]
            guard line.row == row + Int64(offset),
                  line.text.utf8.elementsEqual(expected.utf8) else { return false }
        }
        return true
    }

    /// Include the complete match before spending the remaining read budget on
    /// surrounding rows. The wire range must have a representable exclusive end.
    var contextWindow: (before: Int, after: Int)? {
        guard row >= 0, endRow >= row, endRow < Int64.max,
              endRow - row < Int64(TerminalMuxControl.maximumContextLines) else { return nil }
        let span = Int(endRow - row) + 1
        let spare = TerminalMuxControl.maximumContextLines - span
        let before = Int(min(row, Int64(min(12, spare / 2))))
        let after = Int(min(Int64.max - 1 - endRow, Int64(min(12, spare - before))))
        return (before, span - 1 + after)
    }

    /// The matched part of `text`, when its offsets are present and fall on
    /// character boundaries.
    public var matchedRange: Range<String.Index>? {
        let utf8 = text.utf8
        guard let textStart, let textEnd, 0 <= textStart, textStart <= textEnd, textEnd <= utf8.count,
              let lower = utf8.index(utf8.startIndex, offsetBy: textStart).samePosition(in: text),
              let upper = utf8.index(utf8.startIndex, offsetBy: textEnd).samePosition(in: text) else { return nil }
        return lower..<upper
    }
}

/// A pane's answer to a search: its newest matches, newest first.
public struct TerminalMuxSearchResults: Decodable, Equatable, Sendable {
    public let search: UInt64
    public let matches: [TerminalMuxSearchMatch]
    /// How many of the pane's newest rows were searched.
    public let searchedRows: Int
    /// The native client found coordinates whose text was no longer available.
    /// An older client can omit this field. The other hits remain usable.
    let missingRows: Bool?
    public let error: String?
    public init(search: UInt64, matches: [TerminalMuxSearchMatch], searchedRows: Int, error: String?,
                missingRows: Bool? = nil) {
        self.search = search; self.matches = matches; self.searchedRows = searchedRows; self.error = error
        self.missingRows = missingRows
    }
}

public struct TerminalMuxContextLine: Decodable, Equatable, Sendable, Identifiable {
    public let row: Int64, text: String
    public var id: Int64 { row }
}

public struct TerminalMuxContext: Decodable, Equatable, Sendable {
    public let request: UInt64
    public let lines: [TerminalMuxContextLine]
}

/// A pane size as the mux server keeps it, pixels and dpi included.
public struct TerminalMuxSize: Codable, Equatable, Sendable {
    public let rows: Int, cols: Int, pixelWidth: Int, pixelHeight: Int, dpi: Int
    public init(rows: Int, cols: Int, pixelWidth: Int, pixelHeight: Int, dpi: Int) {
        self.rows = rows; self.cols = cols; self.pixelWidth = pixelWidth; self.pixelHeight = pixelHeight; self.dpi = dpi
    }
}

/// An authenticated mux's exact pane witness. A durable UUID may survive a
/// server restart; its live registration and server incarnation do not. All
/// three must match before automatic reconnect or saved-size recovery.
/// This is identity evidence, not a controller or geometry lease.
public struct TerminalMuxPaneIdentity: Codable, Hashable, Sendable {
    public let incarnation: Data
    public let durablePaneID: Data
    public let registration: Data

    public init(incarnation: Data, durablePaneID: Data, registration: Data) throws {
        guard Self.isIdentifier(incarnation), Self.isIdentifier(durablePaneID),
              Self.isIdentifier(registration) else { throw TerminalInputError.invalidIdentity }
        self.incarnation = incarnation; self.durablePaneID = durablePaneID; self.registration = registration
    }

    private enum CodingKeys: String, CodingKey { case incarnation, durablePaneID, registration }
    public init(from decoder: any Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        try self.init(incarnation: values.decode(Data.self, forKey: .incarnation),
                      durablePaneID: values.decode(Data.self, forKey: .durablePaneID),
                      registration: values.decode(Data.self, forKey: .registration))
    }

    private static func isIdentifier(_ bytes: Data) -> Bool {
        bytes.count == 16 && bytes.contains(where: { $0 != 0 })
    }
}

public enum TerminalMuxEvent: Equatable, Sendable {
    case ready(serverVersion: String)
    /// Names this run of the mux server: the same while it runs, new after it
    /// restarts, even when it numbers its panes as before. Current servers
    /// only, before the first coherent pane list or verified pane identity.
    case incarnation(Data)
    /// A passive preflight or the witness captured before showing the pane.
    /// Nil means continuity could not be established; explicit selection may
    /// still open a fresh view, but cannot inherit saved input/size authority.
    case paneIdentity(paneID: Int, identity: TerminalMuxPaneIdentity?)
    case panes([TerminalMuxPane])
    /// Bytes for the pane's terminal, which must be rows x columns first.
    case output(paneID: Int, rows: Int, columns: Int, bytes: Data)
    /// An ordered reset or other prefix of a replacement screen. Consuming it
    /// alone cannot publish a complete frame or establish input readiness.
    case preparingOutput(paneID: Int, rows: Int, columns: Int, bytes: Data)
    /// The exact server palette, as 263 sRGB RGBA8 entries in the native
    /// terminal palette order. It is transient and precedes completing output.
    case palette(paneID: Int, rgba: Data)
    case paneTitle(paneID: Int, title: String)
    case paneGone(paneID: Int)
    case searchResults(paneID: Int, TerminalMuxSearchResults)
    case context(paneID: Int, TerminalMuxContext)
    /// The phone's size (rows x columns) may be in effect for the pane, and
    /// `desktop` is the size to give back. A nil desktop from an older native
    /// artifact is unconfirmed and cannot retire a saved recovery record.
    case phoneSize(paneID: Int, desktop: TerminalMuxSize?, rows: Int, columns: Int)
    /// The server acknowledged the current desktop-size restore, with no
    /// newer phone resize superseding it. The saved record may be retired.
    case phoneSizeRestored(paneID: Int)
    /// A fresh read observed another grid after the confirmed phone geometry.
    /// The old size record no longer applies to this pane.
    case phoneSizeSuperseded(paneID: Int)
    case phoneSizeRefused(paneID: Int, withdrawRecord: Bool)
    /// The pane's program asked for the mouse (a tap is then a click), or stopped.
    case mouseGrab(paneID: Int, grabbed: Bool)
    /// A pane not on screen has new output.
    case activity(paneID: Int)
    /// The pane's server keeps refusing, as busy, to send its screen and the
    /// session keeps asking (`waiting`), or it answered again.
    case paneWaiting(paneID: Int, waiting: Bool)
    /// Refused before input admission or transmission. Show the notice while
    /// keeping the connection available for viewing and supported input.
    /// This is not an uncertain outcome and never authorizes a resend.
    case inputRejected(paneID: Int, reason: String)
    /// A receipt for an explicitly requested shell. Numeric identifiers are
    /// descriptive; they do not authorize selecting, resizing or typing in it.
    case shellCreated(request: UInt64, paneID: Int, tabID: Int, windowID: Int)
    /// An uncertain result may have created a shell. Never resend it.
    case shellCreationFailed(request: UInt64, reason: String, uncertain: Bool)
    /// The session is over; the channel must close.
    case failed(String)
}

/// The panes a phone left at its own size on one machine, kept across
/// connections. A later connection may restore a size only to the same exact
/// server-issued pane witness, still at the phone's dimensions. A tab/window
/// move does not change that witness; a reused number or restored durable UUID
/// does not substitute for it. Legacy records remain readable but grant no
/// automatic geometry authority.
public final class TerminalMuxPhoneSizes: @unchecked Sendable {
    public struct Record: Codable, Equatable, Sendable {
        public let paneId: Int, tabId: Int, windowId: Int
        /// The server's run; nil for a legacy server that does not name it.
        public let incarnation: Data?
        public let identity: TerminalMuxPaneIdentity?
        public let desktop: TerminalMuxSize
        public let rows: Int, columns: Int

        fileprivate var isValid: Bool {
            paneId >= 0 && tabId >= 0 && windowId >= 0
                && (incarnation.map(TerminalMuxPhoneSizes.isRun) ?? true)
                && (identity == nil || identity?.incarnation == incarnation)
                && (1...512).contains(rows) && (1...512).contains(columns)
                && (1...4096).contains(desktop.rows) && (1...4096).contains(desktop.cols)
                && UInt32(exactly: desktop.pixelWidth) != nil && UInt32(exactly: desktop.pixelHeight) != nil
                && UInt32(exactly: desktop.dpi) != nil
        }

        fileprivate func isCandidate(_ pane: TerminalMuxPane, incarnation: Data?) -> Bool {
            identity != nil && self.incarnation == incarnation && paneId == pane.paneId
                && rows == pane.size.rows && columns == pane.size.cols
        }
        fileprivate func matches(_ pane: TerminalMuxPane, incarnation: Data?, identity: TerminalMuxPaneIdentity?) -> Bool {
            isCandidate(pane, incarnation: incarnation) && self.identity == identity
        }
    }

    fileprivate static func isRun(_ incarnation: Data) -> Bool {
        incarnation.count == 16 && incarnation.contains(where: { $0 != 0 })
    }
    /// More panes than any machine has; older entries beyond it are dropped.
    public static let maximumRecords = 256
    public static let maximumEncodedBytes = 128 * 1024
    private let lock = NSLock()
    private let defaults: UserDefaults
    private let key: String

    public init(workspace: String, machine: String, defaults: UserDefaults = .standard) {
        self.defaults = defaults
        key = "frankenterm.mux.phoneSizes.\(workspace).\(machine)"
    }

    /// Select against the current authoritative inventory before handing any
    /// remembered size to the native client. The client still checks its own
    /// current dimensions at adoption. Duplicate pane IDs are not authority.
    public func records(matching panes: [TerminalMuxPane], incarnation: Data?,
                        identities: [Int: TerminalMuxPaneIdentity] = [:]) -> [Int: Record] {
        if let incarnation, !Self.isRun(incarnation) { return [:] }
        var seen = Set<Int>()
        guard panes.allSatisfy({ seen.insert($0.paneId).inserted }) else { return [:] }
        return lock.withLock {
            let stored = load()
            var result: [Int: Record] = [:]
            for pane in panes {
                if let record = stored[pane.paneId],
                   record.matches(pane, incarnation: incarnation, identity: identities[pane.paneId]) {
                    result[pane.paneId] = record
                }
            }
            return result
        }
    }

    /// Candidates for passive identity queries. This is scheduling metadata,
    /// never permission to adopt or restore a size before `records` verifies it.
    public func candidates(matching panes: [TerminalMuxPane], incarnation: Data?) -> [Int] {
        guard let incarnation, Self.isRun(incarnation),
              Set(panes.map(\.paneId)).count == panes.count else { return [] }
        return lock.withLock {
            let stored = load()
            return panes.compactMap { pane in
                stored[pane.paneId]?.isCandidate(pane, incarnation: incarnation) == true ? pane.paneId : nil
            }
        }
    }

    public func set(pane: TerminalMuxPane, incarnation: Data?, desktop: TerminalMuxSize,
                    rows: Int, columns: Int, identity: TerminalMuxPaneIdentity? = nil) {
        lock.withLock {
            var all = load()
            let record = Record(paneId: pane.paneId, tabId: pane.tabId, windowId: pane.windowId,
                                incarnation: incarnation, identity: identity, desktop: desktop, rows: rows, columns: columns)
            all[pane.paneId] = record.isValid ? record : nil
            store(all)
        }
    }

    public func remove(pane: Int) {
        lock.withLock {
            var all = load(); all[pane] = nil; store(all)
        }
    }

    public func removeAll() { lock.withLock { defaults.removeObject(forKey: key) } }

    private func load() -> [Int: Record] {
        guard let data = defaults.data(forKey: key),
              data.count <= Self.maximumEncodedBytes,
              let decoded = try? JSONDecoder().decode([String: Record].self, from: data),
              decoded.count <= Self.maximumRecords else { return [:] }
        var result: [Int: Record] = [:]
        for (key, record) in decoded {
            guard let pane = Int(key), key == String(pane), pane == record.paneId,
                  record.isValid else { return [:] }
            result[pane] = record
        }
        return result
    }

    private func store(_ all: [Int: Record]) {
        guard !all.isEmpty else { defaults.removeObject(forKey: key); return }
        let kept = all.sorted { $0.key < $1.key }.suffix(Self.maximumRecords)
        let encoded = Dictionary(kept.map { (String($0.key), $0.value) }, uniquingKeysWith: { first, _ in first })
        if let data = try? JSONEncoder().encode(encoded), data.count <= Self.maximumEncodedBytes {
            defaults.set(data, forKey: key)
        }
    }
}

/// The pane the phone was showing on one machine, kept across connections
/// and launches: a connection that dropped while the phone was away comes
/// back to that pane, not to whichever one the desktop has active.
///
/// A verified identity finds the pane even when its number changed; otherwise
/// its number on the same server run does. When neither finds it, the
/// connection opens on the desktop's active pane instead of on no pane.
/// Nothing typed before is ever replayed into that selection.
public final class TerminalMuxShownPane: @unchecked Sendable {
    public struct Record: Codable, Equatable, Sendable {
        public let paneId: Int, tabId: Int, windowId: Int
        /// The server's run when the pane was shown; nil when it did not say.
        public let incarnation: Data?
        public let identity: TerminalMuxPaneIdentity?
        /// The connection ended before the server confirmed input sent to it.
        public var inputUnconfirmed = false
        public init(_ pane: TerminalMuxPane, incarnation: Data?, identity: TerminalMuxPaneIdentity? = nil) {
            paneId = pane.paneId; tabId = pane.tabId; windowId = pane.windowId; self.incarnation = incarnation
            self.identity = identity
        }
        var isValid: Bool {
            paneId >= 0 && tabId >= 0 && windowId >= 0
                && (incarnation.map(TerminalMuxPhoneSizes.isRun) ?? true)
                && (identity == nil || identity?.incarnation == incarnation)
        }
    }
    private let lock = NSLock()
    private let defaults: UserDefaults
    private let key: String
    private static let maximumEncodedBytes = 4096

    public init(workspace: String, machine: String, defaults: UserDefaults = .standard) {
        self.defaults = defaults
        key = "frankenterm.mux.shownPane.\(workspace).\(machine)"
    }

    public var record: Record? {
        lock.withLock { load() }
    }

    private func load() -> Record? {
        guard let data = defaults.data(forKey: key), data.count <= Self.maximumEncodedBytes,
              let record = try? JSONDecoder().decode(Record.self, from: data), record.isValid else { return nil }
        return record
    }

    /// Remembers the pane now shown on the server's run `incarnation`, or that
    /// none is (it closed).
    public func set(_ pane: TerminalMuxPane?, incarnation: Data?, identity: TerminalMuxPaneIdentity? = nil) {
        let next = pane.map { Record($0, incarnation: incarnation, identity: identity) }
        lock.withLock {
            let stored = load()
            guard stored != next || (next == nil && defaults.object(forKey: key) != nil) else { return }
            if let next, next.isValid, let data = try? JSONEncoder().encode(next) { defaults.set(data, forKey: key) }
            else { defaults.removeObject(forKey: key) }
        }
    }

    /// The connection is ending before the server confirmed input sent to the
    /// remembered pane; the next connection that shows it says so.
    public func markInputUnconfirmed() {
        lock.withLock {
            guard var stored = load(),
                  !stored.inputUnconfirmed else { return }
            stored.inputUnconfirmed = true
            if let data = try? JSONEncoder().encode(stored) { defaults.set(data, forKey: key) }
        }
    }

    /// The pane a new connection shows from the server's list (`incarnation`
    /// is the server's run, when it says); nil only when the list is empty.
    /// The remembered pane when it is still there: its verified identity
    /// first, else its number on the same run (or a run the server did not
    /// name). After a restart, or when the remembered pane is gone, the
    /// desktop's active pane, else the first. Nothing typed on an earlier
    /// connection is replayed into the pane this returns.
    public func choose(from panes: [TerminalMuxPane], incarnation: Data?,
                       identities: [Int: TerminalMuxPaneIdentity] = [:]) -> TerminalMuxPane? {
        let fallback = panes.first(where: \.isActive) ?? panes.first
        guard let record = lock.withLock({ load() }) else { return fallback }
        if let expected = record.identity, expected.incarnation == incarnation {
            let matching = panes.filter { identities[$0.paneId] == expected }
            if matching.count == 1 { return matching[0] }
        }
        // Pane numbers restart with the server, so a number from another run
        // names an unrelated pane.
        let sameRun = incarnation == nil || record.incarnation == nil || record.incarnation == incarnation
        if sameRun, let numbered = panes.first(where: { $0.paneId == record.paneId }),
           record.identity == nil || identities[numbered.paneId] == nil || identities[numbered.paneId] == record.identity {
            return numbered
        }
        return fallback
    }
}

/// The protocol state of one connection to a machine's mux server, the same
/// server the desktop attaches to. It does no I/O: the owner passes in what
/// the channel delivered, sends what `outgoing` returns, and drains events.
public protocol TerminalMuxClient: AnyObject, Sendable {
    func receive(_ bytes: Data) throws
    func channelClosed() throws
    /// Up to `limit` bytes to send next; returned bytes count as taken.
    func outgoing(limit: Int) throws -> Data
    func nextEvent() throws -> TerminalMuxEvent?
    /// Advance the client's monotonic clock and return the delay until its next
    /// input, passive identity or render-retry wake, or nil when none is pending. The transport
    /// folds this into its existing service wait; it must not start another
    /// receive loop or replay bytes itself. A thrown failure stops egress.
    func pollInputTimer() throws -> Duration?
    func refreshPanes() throws
    /// One new persistent shell in the server's default domain and a new
    /// window. The reviewed server incarnation must still match. This never
    /// selects the resulting pane, runs a supplied command or retries a spawn.
    func createShell(workspace: String, rows: Int, columns: Int, expectedIncarnation: Data) throws -> UInt64
    /// Passive v71 identity preflight, bounded to eight distinct outstanding
    /// requests. A `paneIdentity` or `paneGone` event settles it; older peers
    /// answer with nil identity locally. It grants no control lease or input.
    func inspectPaneIdentity(pane: Int) throws
    /// Draws the pane from scratch, then every change.
    func show(pane: Int) throws
    func hide(pane: Int) throws
    func write(pane: Int, bytes: Data) throws
    func paste(pane: Int, text: String) throws
    /// Resizes the remote pane, remembering its size before the first resize.
    func resize(pane: Int, rows: Int, columns: Int) throws
    func restoreSize(pane: Int) throws
    /// A size `restoreSize` gave back is not answered yet: the server may not
    /// have applied it, and closing the channel now can lose it on the way.
    func restoring() throws -> Bool
    /// Input sent to the pane is not answered yet: the server may not have
    /// written it, and closing the channel now can lose it on the way. After
    /// the connection ended, some of it may never have arrived.
    func unansweredInput(pane: Int) throws -> Bool
    /// Searches the pane's scrollback on the server, newest rows first; a
    /// `.searchResults` event with the returned id answers.
    func search(pane: Int, text: String, caseSensitive: Bool, regex: Bool) throws -> UInt64
    /// The text of the pane's rows `firstRow..<firstRow+count`; a `.context`
    /// event with the returned id answers.
    func context(pane: Int, firstRow: Int64, count: Int) throws -> UInt64
    /// Turns a mouse wheel `steps` notches (negative toward older output) over
    /// the pane's screen cell: wheel events for a program that asked for the
    /// mouse, arrow keys for a full-screen one, nothing for others.
    func wheel(pane: Int, steps: Int, column: Int, row: Int) throws
    /// After the pane list arrives: takes over a pane an earlier connection
    /// left at the phone's size, if it still has exactly that size, so that
    /// `restoreSize` gives it `desktop`. True when taken over.
    func adoptPhoneSize(pane: Int, desktop: TerminalMuxSize, rows: Int, columns: Int) throws -> Bool
    /// Clicks the left button on the pane's screen cell, for a program that
    /// asked for the mouse.
    func click(pane: Int, column: Int, row: Int) throws
    /// One captured hardware gesture; implementations must reject unsupported
    /// conditional ownership instead of accepting a press they cannot release.
    func pointer(pane: Int, gesture: UInt64, phase: TerminalPointerPhase, button: TerminalPointerButton,
                 column: Int, row: Int, modifiers: TerminalKeyModifiers) throws
}

extension TerminalMuxClient {
    public func createShell(workspace: String, rows: Int, columns: Int, expectedIncarnation: Data) throws -> UInt64 {
        throw TerminalMuxShellCreationError.unavailable
    }
    /// Protocol adapters with no internal input timers need no extra wake.
    public func pollInputTimer() throws -> Duration? { nil }
    /// A client without a mouse ignores clicks.
    public func click(pane: Int, column: Int, row: Int) throws {}
    public func pointer(pane: Int, gesture: UInt64, phase: TerminalPointerPhase, button: TerminalPointerButton,
                        column: Int, row: Int, modifiers: TerminalKeyModifiers) throws {
        throw TerminalInputError.unavailable
    }
    /// A client without a wheel ignores it.
    public func wheel(pane: Int, steps: Int, column: Int, row: Int) throws {}
    /// A client that keeps no sizes takes over none.
    public func adoptPhoneSize(pane: Int, desktop: TerminalMuxSize, rows: Int, columns: Int) throws -> Bool { false }
    /// A client that keeps no sizes waits on no restore.
    public func restoring() throws -> Bool { false }
    /// A client that tracks no answers waits on none.
    public func unansweredInput(pane: Int) throws -> Bool { false }
}

/// A phone-local restriction for one connection, not a server controller lease.
/// Changing it requires a new connection after the previous owner has settled.
public enum TerminalMuxAccessMode: String, Equatable, Sendable {
    case viewOnly
    /// Keys, paste and pointer input use the pane's existing geometry.
    /// Input permission alone must never resize another client's terminal.
    case inputOnly
    /// Input plus explicit permission to fit the shared pane to this phone.
    case interactive
    public var permitsInput: Bool { self != .viewOnly }
    public var controlsSize: Bool { self == .interactive }
    /// A connection that can type can open a new tab, as on the desktop. An
    /// observer cannot.
    public var permitsShellCreation: Bool { permitsInput }
}

public enum TerminalMuxShellCreationError: Error, Equatable, Sendable, LocalizedError {
    case unavailable, stale, busy, invalid
    public var errorDescription: String? {
        switch self {
        case .unavailable: return "New persistent shells require a current mux connection with interactive permission."
        case .stale: return "This connection or review changed. Review the new shell again."
        case .busy: return "A shell creation is already awaiting its result."
        case .invalid: return "Choose a workspace of 1–256 UTF-8 bytes without control characters and a supported terminal size."
        }
    }
}

public enum TerminalMuxError: Error, Equatable, Sendable, LocalizedError {
    /// Nothing answered at the machine's mux socket.
    case unavailable
    /// The mux server speaks another protocol or ended the session.
    case failed(String)
    /// The server lists no panes to attach to.
    case noPanes
    public var errorDescription: String? {
        switch self {
        case .unavailable: return "No FrankenTerm mux is running on this machine."
        case .failed(let reason): return "The machine's FrankenTerm mux ended the session: \(reason)"
        case .noPanes: return "The machine's FrankenTerm mux has no panes."
        }
    }
}

/// Shared between a mux-attached terminal's transport and its screen: the
/// machine's panes, the one on screen, and the user's requests. The transport
/// publishes; the screen requests a pane or reports visibility, and the
/// transport acts on its next service turn. Thread-safe; callbacks are
/// invoked outside the lock.
public final class TerminalMuxControl: @unchecked Sendable {
    /// Separate from titles/search state: exact input destinations are invalidated
    /// only by selection, registration loss and connection retirement.
    public let inputRouting: TerminalMuxInputRouting
    public let accessMode: TerminalMuxAccessMode
    public struct SearchQuery: Equatable, Sendable {
        public let text: String
        public let caseSensitive: Bool, regex: Bool
        public init(text: String, caseSensitive: Bool, regex: Bool) {
            self.text = text; self.caseSensitive = caseSensitive; self.regex = regex
        }
    }
    /// A search across some of the machine's panes, filling in as each answers.
    public struct Search: Equatable, Sendable {
        public let id: UUID
        public let query: SearchQuery
        public let panes: [Int]
        /// A result can only navigate from the original visit to the original pane registration.
        var navigationPlans: [Int: TerminalMuxInputRouting.NavigationPlan] = [:]
        /// Panes that have not answered yet.
        public var pending: Set<Int>
        public var results: [Int: TerminalMuxSearchResults] = [:]
        /// A partial result must not be presented as an exhaustive negative.
        public var issue: String?
        public var limitReached = false
    }
    /// Rows around one match, for reading it in place.
    public struct Context: Equatable, Sendable {
        public let id: UUID
        public let pane: Int, row: Int64
        public var lines: [TerminalMuxContextLine]?
        public var error: String?
        public let firstRow: Int64, rowCount: Int
        var plan: TerminalMuxInputRouting.NavigationPlan?
    }
    /// Captured for the confirmation sheet. It belongs to one live control
    /// and server run; an identical-looking replacement connection cannot use it.
    public struct ShellCreationPlan: Identifiable, Equatable, Sendable {
        public let id: UUID
        fileprivate let owner: UUID
        public let incarnation: Data
        public let workspace: String
        public let rows: Int, columns: Int
    }
    public struct ShellCreation: Equatable, Sendable {
        public enum Outcome: Equatable, Sendable {
            case queued, awaitingReply
            case created(pane: Int, tab: Int, window: Int)
            case failed(reason: String, uncertain: Bool)
        }
        public let plan: ShellCreationPlan
        public fileprivate(set) var request: UInt64?
        public fileprivate(set) var outcome: Outcome
        public var pending: Bool {
            switch outcome { case .queued, .awaitingReply: return true; default: return false }
        }
        public var message: String {
            switch outcome {
            case .queued, .awaitingReply: return "Opening a new tab…"
            case .created(let pane, _, _): return "Opened pane \(pane)."
            case .failed(let reason, let uncertain):
                return uncertain ? "The new tab may not have opened. \(reason)" : "The new tab did not open. \(reason)"
            }
        }
    }
    public struct State: Equatable, Sendable {
        /// Callbacks cross executors outside the lock. Consumers compare this
        /// witness with current.revision before applying a delayed snapshot.
        public var revision = UUID()
        public var panes: [TerminalMuxPane] = []
        public var shown: Int?
        public var visible = false
        /// A visible companion keeps receiving output while the focused view
        /// alone fits the pane to the phone's grid.
        public var sizeControlEnabled = true
        /// Keep the shared grid locally for this pane visit after the mux
        /// declined a fit. Input and shell permissions are unchanged.
        public fileprivate(set) var refusedFitPane: Int?
        public var search: Search?
        public var context: Context?
        /// Why the mux server ended an attached session (a reply this app
        /// could not read, say), when it was not the connection dropping.
        public var failure: String?
        /// This pane's display is suspended until a fresh visit receives a bounded grid.
        public var paneTooLargeToView = false
        /// What changed while the phone was away that the screen should say,
        /// such as the pane it was showing having closed.
        public var notice: String?
        /// A connection to the shown pane ended before its server confirmed
        /// input sent to it: this connection, or on return the last one.
        public var inputUnconfirmed = false
        /// The shown pane's program has asked for the mouse: a tap clicks.
        public var mouseGrabbed = false
        /// Panes with output the phone has not had on screen since it arrived.
        /// One leaves this set when it comes on screen.
        public var unread: Set<Int> = []
        /// Panes whose server keeps refusing, as busy, to send their screen;
        /// the transport keeps asking. One leaves when its server answers.
        public var waiting: Set<Int> = []
        /// A captured request expired before the transport could apply it. The
        /// original presenter can stop waiting without selecting a substitute.
        public var rejectedNavigation: TerminalMuxInputRouting.NavigationPlan?
        /// Present only after the authenticated mux handshake and initial list.
        public var shellCreationIncarnation: Data?
        public var shellCreation: ShellCreation?
    }
    private let lock = NSLock()
    private var state = State()
    private var requested: TerminalMuxInputRouting.NavigationPlan?
    /// The person's pane choice since the latest New Tab request: none, one
    /// still in its keyboard handoff, or one the transport took.
    private enum PaneChoice { case none, pending(TerminalMuxInputRouting.NavigationPlan), taken }
    private var paneChoice = PaneChoice.none
    private var pendingSearch: Search?
    private var pendingContext: (id: UUID, first: Int64, count: Int)?
    private var waker: (@Sendable () -> Void)?
    private var observer: (@Sendable (State) -> Void)?
    private var unreadObserver: (@Sendable (Bool) -> Void)?
    /// When each pane last left the screen. Giving it its own size back makes
    /// its program redraw, which is not new output.
    private var leftScreen: [Int: ContinuousClock.Instant] = [:]
    private let settle: Duration
    private var queriesEnded = false
    private let shellCreationOwner = UUID()
    private var shellCreationReview: UUID?
    private var pendingShellCreation: ShellCreationPlan?

    public static let maximumSearchPanes = 128
    public static let maximumSearchMatches = 512
    public static let maximumSearchTextBytes = 512 * 1024
    public static let maximumMatchesPerPane = 128
    public static let maximumContextLines = 256
    public static let maximumContextTextBytes = 128 * 1024
    private static let maximumLineBytes = 16 * 1024

    /// `settle`: how long after a pane leaves the screen its output is taken
    /// for the redraw at its own size rather than news.
    public init(settle: Duration = .seconds(3), accessMode: TerminalMuxAccessMode = .interactive) {
        self.settle = settle; self.accessMode = accessMode
        inputRouting = TerminalMuxInputRouting(permitsInput: accessMode.permitsInput)
    }

    public var current: State { lock.withLock { state } }

    /// Presentation can narrow, never expand, the connection's permissions.
    public var controlsSize: Bool { accessMode.controlsSize && lock.withLock { state.sizeControlEnabled } }

    /// Check again at transport admission. The view can have a layout in
    /// flight when the server refuses an earlier change to this pane.
    public var acceptsViewportResize: Bool {
        accessMode.controlsSize && lock.withLock {
            !queriesEnded && state.visible && state.shown != nil
                && state.sizeControlEnabled && state.refusedFitPane == nil
        }
    }

    public func recordRefusedFit(pane: Int) {
        update { state in
            guard !queriesEnded, state.shown == pane, state.refusedFitPane == nil else { return false }
            state.refusedFitPane = pane
            return true
        }
    }

    public var canCreateShell: Bool { lock.withLock { canCreateShellLocked } }

    private var canCreateShellLocked: Bool {
        !queriesEnded && accessMode.permitsShellCreation && state.visible && state.sizeControlEnabled
            && state.shellCreationIncarnation != nil && state.shellCreation?.pending != true
    }

    public func prepareShellCreation(workspace: String, rows: Int = 24, columns: Int = 80) throws -> ShellCreationPlan {
        try lock.withLock {
            guard state.shellCreation?.pending != true else { throw TerminalMuxShellCreationError.busy }
            guard canCreateShellLocked, let incarnation = state.shellCreationIncarnation else {
                throw TerminalMuxShellCreationError.unavailable
            }
            guard (1...256).contains(workspace.utf8.count),
                  !workspace.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) }),
                  (1...512).contains(rows), (1...512).contains(columns),
                  rows <= TerminalSessionGeometry.maximumShownCells / columns else {
                throw TerminalMuxShellCreationError.invalid
            }
            let plan = ShellCreationPlan(id: UUID(), owner: shellCreationOwner, incarnation: incarnation,
                                         workspace: workspace, rows: rows, columns: columns)
            shellCreationReview = plan.id
            return plan
        }
    }

    public func cancelShellCreationReview(_ plan: ShellCreationPlan) {
        lock.withLock { if shellCreationReview == plan.id { shellCreationReview = nil } }
    }

    public func requestShellCreation(_ plan: ShellCreationPlan) throws {
        let (notify, snapshot, wake) = try lock.withLock {
            guard canCreateShellLocked, plan.owner == shellCreationOwner,
                  shellCreationReview == plan.id, state.shellCreationIncarnation == plan.incarnation else {
                throw TerminalMuxShellCreationError.stale
            }
            shellCreationReview = nil
            state.shellCreation = ShellCreation(plan: plan, request: nil, outcome: .queued)
            pendingShellCreation = plan; state.revision = UUID()
            paneChoice = .none
            return (observer, state, waker)
        }
        notify?(snapshot); wake?()
    }

    /// The person starts switching to a pane. Called when the choice is made,
    /// before its keyboard handoff: the transport only sees the request after
    /// that, and the tab a New Tab opens meanwhile must not override it.
    public func notePaneChoice(_ plan: TerminalMuxInputRouting.NavigationPlan) {
        lock.withLock { paneChoice = .pending(plan) }
    }

    /// The choice's keyboard handoff failed or was cancelled before the
    /// transport saw it. An exact choice stays valid while tabs are added, so
    /// left pending it would keep a New Tab's tab hidden while the phone stays
    /// on the old pane. Clears only this pending plan, never a newer choice or
    /// one the transport already took.
    public func abandonPaneChoice(_ plan: TerminalMuxInputRouting.NavigationPlan) {
        lock.withLock {
            if case .pending(let pending) = paneChoice, pending == plan { paneChoice = .none }
        }
    }

    /// Whether a pane chosen after the latest New Tab request keeps that
    /// request's tab in the background: the transport took the choice, or it
    /// is still in its handoff and can still be taken. A choice that can no
    /// longer land, such as a removed target or a relative move whose ring
    /// changed, does not, so the new tab is shown rather than neither. An exact
    /// pane choice remains valid when that new tab is merely added to the list.
    public var paneChosenSinceShellCreation: Bool {
        lock.withLock {
            switch paneChoice {
            case .none: return false
            case .taken: return true
            case .pending(let plan): return (try? inputRouting.validateNavigation(plan)) != nil
            }
        }
    }

    /// Under the control lock. Once focus leaves, returning cannot revive an
    /// unconsumed creation request or a confirmation sheet from the old visit.
    private func cancelUnsentShellCreation() {
        shellCreationReview = nil
        guard pendingShellCreation != nil else { return }
        pendingShellCreation = nil
        state.shellCreation?.outcome = .failed(reason: "The connection is no longer active.", uncertain: false)
    }

    /// Releasing local size control stops the view following the phone's
    /// grid and keeps the pane subscribed. A size this connection already
    /// gave the pane stays until the pane leaves the screen, and a companion
    /// gives the phone's size only to a pane too large to draw at its own.
    /// This changes neither input permission nor the exact selected pane, and
    /// grants no server-side exclusive lease.
    public func setSizeControlEnabled(_ enabled: Bool) {
        let (wake, notify, snapshot) = lock.withLock { () -> ((@Sendable () -> Void)?, (@Sendable (State) -> Void)?, State) in
            guard !queriesEnded, state.sizeControlEnabled != enabled else { return (nil, nil, state) }
            state.sizeControlEnabled = enabled; state.revision = UUID()
            if !enabled { cancelUnsentShellCreation() }
            return (waker, observer, state)
        }
        notify?(snapshot); wake?()
    }

    /// The screen's change handler, called with each new state.
    public func observe(_ handler: @escaping @Sendable (State) -> Void) {
        let snapshot = lock.withLock { observer = handler; return state }
        handler(snapshot)
    }

    /// Called with whether any pane is unread, each time that changes. Unlike
    /// `observe`, it is for a machine off screen: it changes at most twice for
    /// each time a pane comes on screen or closes.
    public func observeUnread(_ handler: @escaping @Sendable (Bool) -> Void) {
        let unread = lock.withLock { unreadObserver = handler; return !state.unread.isEmpty }
        handler(unread)
    }

    /// The transport saw output on a pane. It is unread unless it is on
    /// screen or only just left it.
    public func noteActivity(pane: Int) {
        let (notify, snapshot, flipped) = lock.withLock { () -> ((@Sendable (State) -> Void)?, State, (@Sendable (Bool) -> Void)?) in
            guard !(state.visible && state.shown == pane), !state.unread.contains(pane),
                  state.panes.contains(where: { $0.paneId == pane }),
                  leftScreen[pane].map({ ContinuousClock.now - $0 >= settle }) ?? true else { return (nil, state, nil) }
            state.unread.insert(pane); state.revision = UUID()
            return (observer, state, state.unread.count == 1 ? unreadObserver : nil)
        }
        notify?(snapshot); flipped?(true)
    }

    /// Under lock: the pane on screen (`shown` while `visible`) is read; one
    /// that leaves the screen starts settling. Returns the unread observer
    /// when the last unread pane was read.
    private func moveScreen(shown: Int?, visible: Bool) -> (@Sendable (Bool) -> Void)? {
        let old = state.visible ? state.shown : nil
        let new = visible ? shown : nil
        if let old, old != new { leftScreen[old] = .now }
        guard let new, state.unread.remove(new) != nil, state.unread.isEmpty else { return nil }
        return unreadObserver
    }

    /// Capture an immediate picker request. Gesture callers capture earlier and
    /// use request(_:) after their existing source-bound keyboard handoff.
    public func request(pane: Int) {
        guard let plan = try? inputRouting.navigation(pane: pane) else { return }
        try? request(plan)
    }

    public func request(_ plan: TerminalMuxInputRouting.NavigationPlan) throws {
        let (wake, notify, snapshot) = try lock.withLock {
            guard !queriesEnded, state.visible,
                  state.panes.contains(where: { $0.paneId == plan.paneID }) else { throw TerminalInputError.stale }
            try inputRouting.validateNavigation(plan)
            _ = inputRouting.discardPointersWithoutWaking()
            requested = plan; state.rejectedNavigation = nil; state.revision = UUID()
            return (waker, observer, state)
        }
        notify?(snapshot); wake?()
    }

    /// The view supplies its immutable displayed visit. Neither a delayed
    /// gesture nor a blocked native writer may resolve a new target later.
    public func scroll(steps: Int, column: Int, row: Int,
                       destination: TerminalMuxInputRouting.Destination) throws {
        let admission = try lock.withLock {
            guard !queriesEnded, state.visible, requested == nil,
                  state.shown == destination.paneID else { throw TerminalInputError.stale }
            return try inputRouting.admitPointer(.wheel(steps: steps, column: column, row: row), destination: destination)
        }
        admission.wake?()
    }

    public func click(column: Int, row: Int,
                      destination: TerminalMuxInputRouting.Destination) throws {
        let admission = try lock.withLock {
            guard !queriesEnded, state.visible, state.mouseGrabbed, requested == nil,
                  state.shown == destination.paneID else { throw TerminalInputError.stale }
            return try inputRouting.admitPointer(.click(column: column, row: row), destination: destination)
        }
        admission.wake?()
    }

    public func pointer(phase: TerminalPointerPhase, button: TerminalPointerButton, gesture: UUID,
                        column: Int, row: Int, modifiers: TerminalKeyModifiers,
                        destination: TerminalMuxInputRouting.Destination) throws {
        let admission = try lock.withLock {
            guard !queriesEnded else { throw TerminalInputError.stale }
            if phase != .up {
                guard state.visible, state.mouseGrabbed, requested == nil,
                      state.shown == destination.paneID else { throw TerminalInputError.stale }
            }
            return try inputRouting.admitPointer(.button(phase, button, gesture: gesture,
                column: column, row: row, modifiers: modifiers), destination: destination)
        }
        admission.wake?()
    }

    public func cancelPointer(gesture: UUID, destination: TerminalMuxInputRouting.Destination) {
        let wake = inputRouting.cancelPointer(gesture: gesture, destination: destination)
        wake?()
    }

    /// Whether the shown pane's program has the mouse (transport side).
    public func setMouseGrabbed(_ grabbed: Bool) {
        let (wake, notify, snapshot) = lock.withLock { () -> ((@Sendable () -> Void)?, (@Sendable (State) -> Void)?, State) in
            guard state.mouseGrabbed != grabbed else { return (nil, nil, state) }
            let wake = inputRouting.discardPointersWithoutWaking()
            state.mouseGrabbed = grabbed; state.revision = UUID()
            return (wake, observer, state)
        }
        notify?(snapshot); wake?()
    }

    /// Whether the pane's server keeps refusing, as busy, to send its screen
    /// (transport side). Only a listed pane can be waiting.
    public func setWaiting(pane: Int, _ waiting: Bool) {
        update { state in
            guard waiting else { return state.waiting.remove(pane) != nil }
            guard state.panes.contains(where: { $0.paneId == pane }) else { return false }
            return state.waiting.insert(pane).inserted
        }
    }

    /// Whether the machine is on screen. A visible pane is drawn; only one
    /// with enabled size control is fitted remotely. Hidden panes relinquish it.
    public func setVisible(_ visible: Bool) {
        let (wake, notify, snapshot, read) = lock.withLock { () -> ((@Sendable () -> Void)?, (@Sendable (State) -> Void)?, State, (@Sendable (Bool) -> Void)?) in
            guard state.visible != visible else { return (nil, nil, state, nil) }
            if !visible {
                cancelUnsentShellCreation()
                _ = inputRouting.discardPointersWithoutWaking()
                if let requested { state.rejectedNavigation = requested; self.requested = nil }
            }
            let read = moveScreen(shown: state.shown, visible: visible)
            state.visible = visible; state.revision = UUID(); return (waker, observer, state, read)
        }
        notify?(snapshot)
        read?(false)
        wake?()
    }

    /// Searches `panes` (the machine's, by id); `current.search` fills in as
    /// each answers. A new search replaces the last one.
    @discardableResult
    public func search(_ query: SearchQuery, panes: [Int]) -> UUID {
        requestSearch(query, panes: panes, onlyIfIdle: false).id
    }

    /// Claims an unused query slot without replacing another screen's search
    /// or context. The claim and pending-work publication share the same lock.
    @discardableResult
    public func searchIfIdle(_ query: SearchQuery, panes: [Int]) -> UUID? {
        let request = requestSearch(query, panes: panes, onlyIfIdle: true)
        return request.admitted ? request.id : nil
    }

    private func requestSearch(_ query: SearchQuery, panes: [Int], onlyIfIdle: Bool) -> (id: UUID, admitted: Bool) {
        let id = UUID()
        var admitted = false
        let (notify, snapshot, wake) = lock.withLock { () -> ((@Sendable (State) -> Void)?, State, (@Sendable () -> Void)?) in
            guard !onlyIfIdle || (state.search == nil && state.context == nil) else { return (nil, state, nil) }
            admitted = true
            let validText = (1...4096).contains(query.text.utf8.count)
            let validPanes = !panes.isEmpty && panes.count <= Self.maximumSearchPanes
                && Set(panes).count == panes.count && panes.allSatisfy { id in
                    id >= 0 && state.panes.contains { $0.paneId == id }
                }
            let storedQuery = validText ? query : SearchQuery(text: "", caseSensitive: query.caseSensitive, regex: query.regex)
            var search = Search(id: id, query: storedQuery, panes: validPanes ? panes : [], pending: [])
            if queriesEnded { search.issue = "This connection is closed. Reconnect to search again." }
            else if !validText { search.issue = "Enter between 1 and 4,096 UTF-8 bytes to search." }
            else if !validPanes { search.issue = "Choose at most 128 distinct, currently available panes." }
            else {
                search.pending = Set(panes)
                for pane in panes {
                    search.navigationPlans[pane] = try? inputRouting.navigation(pane: pane)
                }
            }
            state.search = search; state.context = nil; pendingContext = nil
            // Publish state and work in the SAME critical section. A reentrant
            // observer clearing/replacing this search cannot revive old work.
            pendingSearch = search.pending.isEmpty ? nil : search
            state.revision = UUID()
            return (observer, state, waker)
        }
        notify?(snapshot); wake?()
        return (id, admitted)
    }

    /// Releases only the captured search and its unsent work. Context readers
    /// have separate ownership and may start after this search's admission;
    /// releasing a fleet query must preserve their state and pending requests.
    public func clearSearch(_ id: UUID) {
        let (notify, snapshot, wake) = lock.withLock { () -> ((@Sendable (State) -> Void)?, State, (@Sendable () -> Void)?) in
            guard state.search?.id == id else { return (nil, state, nil) }
            if pendingSearch?.id == id { pendingSearch = nil }
            state.search = nil; state.revision = UUID()
            return (observer, state, waker)
        }
        notify?(snapshot); wake?()
    }

    public func clearSearch() {
        let (notify, snapshot, wake) = lock.withLock {
            pendingSearch = nil; pendingContext = nil
            state.search = nil; state.context = nil; state.revision = UUID()
            return (observer, state, waker)
        }
        notify?(snapshot); wake?()
    }

    /// Preserve already received results while stopping unsent work. The wire
    /// driver still owns any sent request until its actual response or close.
    public func cancelSearch(_ id: UUID) {
        finishSearch(id, reason: "Search stopped. Results are incomplete.")
    }

    public func finishSearch(_ id: UUID, reason: String) {
        let (notify, snapshot, wake) = lock.withLock { () -> ((@Sendable (State) -> Void)?, State, (@Sendable () -> Void)?) in
            guard state.search?.id == id, state.search?.pending.isEmpty == false else { return (nil, state, nil) }
            state.search?.pending.removeAll()
            state.search?.issue = Self.boundedError(reason)
            if pendingSearch?.id == id { pendingSearch = nil }
            state.revision = UUID()
            return (observer, state, waker)
        }
        notify?(snapshot); wake?()
    }

    /// Resolve against both the captured query and the routing owner's current
    /// registrations. Metadata callbacks may trail routing changes.
    public func navigationForSearchMatch(_ match: TerminalMuxSearchMatch, pane: Int,
                                         searchID: UUID) -> TerminalMuxInputRouting.NavigationPlan? {
        lock.withLock {
            guard !queriesEnded, let search = state.search, search.id == searchID,
                  search.results[pane]?.matches.contains(match) == true else { return nil }
            return currentSearchPlan(search, pane: pane)
        }
    }

    /// The wire addresses panes by number. Read only under the registration
    /// captured by this search, including when inventory publication lags routing.
    public func isCurrentSearchPane(_ pane: Int, searchID: UUID) -> Bool {
        lock.withLock {
            guard !queriesEnded, let search = state.search, search.id == searchID else { return false }
            return currentSearchPlan(search, pane: pane) != nil
        }
    }

    private func currentSearchPlan(_ search: Search?, pane: Int) -> TerminalMuxInputRouting.NavigationPlan? {
        guard let plan = search?.navigationPlans[pane],
              (try? inputRouting.validateNavigation(plan)) != nil else { return nil }
        return plan
    }

    /// Reads the rows around `row` of `pane` into `current.context`.
    /// A result reader supplies searchID to refuse a replaced/expired hit.
    public func readContext(pane: Int, row: Int64, before: Int = 12, after: Int = 12, searchID: UUID? = nil) {
        _ = requestContext(pane: pane, row: row, before: before, after: after, searchID: searchID)
    }

    /// Keep the request identity so a dismissed reader releases only its own rows.
    public func readContext(for match: TerminalMuxSearchMatch, pane: Int, searchID: UUID) -> UUID? {
        guard let window = match.contextWindow else { return nil }
        return requestContext(pane: pane, row: match.row, before: window.before,
                              after: window.after, searchID: searchID, match: match)
    }

    /// Fleet searches release each machine's search slot after harvesting its
    /// replies. Inspect a retained match only if the machine's query slots
    /// remain free and its original pane registration and visit still exist.
    func readContextIfIdle(for match: TerminalMuxSearchMatch, plan: TerminalMuxInputRouting.NavigationPlan,
                           id: UUID) -> Bool {
        guard let window = match.contextWindow else { return false }
        return requestContext(pane: plan.paneID, row: match.row, before: window.before,
            after: window.after, searchID: nil, plan: plan, id: id) != nil
    }

    private func requestContext(pane: Int, row: Int64, before: Int, after: Int,
                                searchID: UUID?, match: TerminalMuxSearchMatch? = nil,
                                plan: TerminalMuxInputRouting.NavigationPlan? = nil, id: UUID = UUID()) -> UUID? {
        var admitted = false
        let (notify, snapshot, wake) = lock.withLock { () -> ((@Sendable (State) -> Void)?, State, (@Sendable () -> Void)?) in
            if let plan {
                guard !queriesEnded, state.context == nil, state.search == nil,
                      (try? inputRouting.validateNavigation(plan)) != nil else { return (nil, state, nil) }
            }
            admitted = true
            pendingContext = nil
            var problem: String?
            var first: Int64 = 0, count = 0
            if queriesEnded { problem = "This connection is closed. Reconnect to read its rows." }
            else if pane < 0 || !state.panes.contains(where: { $0.paneId == pane }) {
                problem = "This pane is no longer available."
            } else if let searchID, state.search?.id != searchID
                || state.search?.results[pane]?.matches.contains(where: {
                    if let match { return $0 == match }
                    return $0.row == row
                }) != true
                || currentSearchPlan(state.search, pane: pane) == nil {
                problem = "This search result changed. Search again before reading its rows."
            } else if row < 0 || !(0..<Self.maximumContextLines).contains(before)
                || !(0..<Self.maximumContextLines).contains(after)
                || before + after >= Self.maximumContextLines {
                problem = "The requested context range is invalid or too large."
            } else {
                first = max(0, row - Int64(before))
                count = Int(row - first) + after + 1
                if first > Int64.max - Int64(count) { problem = "The requested context range is invalid or too large." }
            }
            state.context = Context(id: id, pane: pane, row: row, lines: problem == nil ? nil : [],
                                    error: problem, firstRow: first, rowCount: count,
                                    plan: plan ?? (searchID == nil ? nil : state.search?.navigationPlans[pane]))
            if problem == nil { pendingContext = (id, first, count) }
            state.revision = UUID()
            return (observer, state, waker)
        }
        notify?(snapshot); wake?()
        return admitted ? id : nil
    }

    /// Recheck when the transport's context slot opens. A queued read can
    /// outlive its pane registration while an older RPC is finishing.
    func contextCanDispatch(_ id: UUID) -> Bool {
        lock.withLock {
            guard !queriesEnded, let context = state.context, context.id == id, context.lines == nil else { return false }
            guard let plan = context.plan else { return true }
            return (try? inputRouting.validateNavigation(plan)) != nil
        }
    }

    public func clearContext() { releaseContext(nil) }

    public func clearContext(_ id: UUID) { releaseContext(id) }

    private func releaseContext(_ id: UUID?) {
        let (notify, snapshot, wake) = lock.withLock { () -> ((@Sendable (State) -> Void)?, State, (@Sendable () -> Void)?) in
            guard id == nil || state.context?.id == id else { return (nil, state, nil) }
            pendingContext = nil; state.context = nil; state.revision = UUID()
            return (observer, state, waker)
        }
        notify?(snapshot); wake?()
    }

    private func update(_ change: (inout State) -> Bool) {
        let (notify, snapshot) = lock.withLock { () -> ((@Sendable (State) -> Void)?, State) in
            guard change(&state) else { return (nil, state) }
            state.revision = UUID()
            return (observer, state)
        }
        notify?(snapshot)
    }

    // MARK: transport side

    /// Only the authenticated channel owner publishes this after its first
    /// coherent inventory. Legacy peers remain useful for viewing.
    public func enableShellCreation(incarnation: Data?) {
        update { state in
            guard !queriesEnded, let incarnation, TerminalMuxPhoneSizes.isRun(incarnation),
                  state.shellCreationIncarnation == nil else { return false }
            state.shellCreationIncarnation = incarnation
            return true
        }
    }

    public var hasPendingShellCreation: Bool { lock.withLock { pendingShellCreation != nil } }

    /// Called once, after foreground authorization, with no suspension before
    /// native admission. A hidden/retired request never transfers to a new owner.
    public func takeShellCreation() -> ShellCreationPlan? {
        let (plan, notify, snapshot) = lock.withLock { () -> (ShellCreationPlan?, (@Sendable (State) -> Void)?, State) in
            guard let plan = pendingShellCreation else { return (nil, nil, state) }
            pendingShellCreation = nil
            guard !queriesEnded, state.visible, state.sizeControlEnabled, accessMode.permitsShellCreation,
                  state.shellCreationIncarnation == plan.incarnation else {
                state.shellCreation?.outcome = .failed(reason: "The connection is no longer active.", uncertain: false)
                state.revision = UUID(); return (nil, observer, state)
            }
            // A concurrent close cannot label an operation claimed by native
            // admission as definitely unsent before its serial is returned.
            state.shellCreation?.outcome = .awaitingReply
            state.revision = UUID()
            return (plan, nil, state)
        }
        notify?(snapshot)
        return plan
    }

    public func shellCreationAdmitted(_ id: UUID, request: UInt64) {
        update { state in
            guard request > 0, state.shellCreation?.plan.id == id, state.shellCreation?.request == nil else { return false }
            state.shellCreation?.request = request
            state.shellCreation?.outcome = queriesEnded
                ? .failed(reason: "The connection closed before confirmation.", uncertain: true) : .awaitingReply
            return true
        }
    }

    public func shellCreationRejected(_ id: UUID, reason: String) {
        update { state in
            guard state.shellCreation?.plan.id == id, state.shellCreation?.request == nil else { return false }
            state.shellCreation?.outcome = .failed(reason: Self.boundedError(reason), uncertain: false)
            return true
        }
    }

    @discardableResult
    public func finishShellCreation(request: UInt64, outcome: ShellCreation.Outcome) -> Bool {
        var matched = false
        update { state in
            guard request > 0, let creation = state.shellCreation, creation.request == request else { return false }
            switch creation.outcome {
            case .awaitingReply, .failed(_, true): break
            default: return false
            }
            switch outcome {
            case .created(let pane, let tab, let window):
                guard pane >= 0, tab >= 0, window >= 0 else { return false }
                state.shellCreation?.outcome = outcome
            case .failed(let reason, let uncertain):
                state.shellCreation?.outcome = .failed(reason: Self.boundedError(reason), uncertain: uncertain)
            default: return false
            }
            matched = true
            return true
        }
        return matched
    }

    /// The attached session is ending for `reason`; the screen shows it.
    public func recordFailure(_ reason: String) {
        update { state in
            state.failure = Self.boundedError(reason)
            return true
        }
    }

    /// The attached View Only session is ending because its pane outgrew what
    /// the phone can draw; the screen may take the pane at the phone's size.
    public func recordPaneTooLargeToView(_ reason: String) {
        update { state in
            state.failure = Self.boundedError(reason)
            state.paneTooLargeToView = true
            return true
        }
    }

    /// Keep discovery and history available while the selected viewport is too
    /// large. Retire its old visit before an already queued frame can reopen input.
    public func suspendOversizedPane(_ pane: Int) throws {
        _ = try inputRouting.select(pane: pane, renewingVisit: true)
        update { state in
            guard state.shown == pane, !state.paneTooLargeToView else { return false }
            state.paneTooLargeToView = true
            return true
        }
    }

    public func didApplyPaneOutput(_ destination: TerminalMuxInputRouting.Destination) {
        inputRouting.didApplyOutput(destination)
        update { state in
            guard state.paneTooLargeToView, state.shown == destination.paneID else { return false }
            let routing = inputRouting.current
            guard routing.ready, routing.destination == destination else { return false }
            state.paneTooLargeToView = false
            return true
        }
    }

    /// Something the screen should say once about this attachment.
    public func recordNotice(_ notice: String) {
        update { state in
            state.notice = notice
            return true
        }
    }

    /// See `State.inputUnconfirmed`. The screen says the input may or may not
    /// have arrived; nothing is sent again.
    public func recordInputUnconfirmed() {
        update { state in
            guard !state.inputUnconfirmed else { return false }
            state.inputUnconfirmed = true
            return true
        }
    }

    /// The search to start, once.
    public func takeSearch() -> Search? { lock.withLock { defer { pendingSearch = nil }; return pendingSearch } }

    /// The rows to read, once: the context's id, pane, first row and count.
    public func takeContext() -> (id: UUID, pane: Int, first: Int64, count: Int)? {
        lock.withLock {
            defer { pendingContext = nil }
            guard let pending = pendingContext, let context = state.context, context.id == pending.id else { return nil }
            return (pending.id, context.pane, pending.first, pending.count)
        }
    }

    /// One pane's answer; answers to a replaced search are dropped.
    public func deliver(search id: UUID, pane: Int, results: TerminalMuxSearchResults) {
        update { state in
            guard var search = state.search, search.id == id, search.pending.contains(pane) else { return false }
            var remainingMatches = Self.maximumSearchMatches - search.results.values.reduce(0) { $0 + $1.matches.count }
            var remainingBytes = Self.maximumSearchTextBytes - search.results.values.reduce(0) { sum, value in
                sum + value.matches.reduce(0) { $0 + $1.text.utf8.count }
            }
            var matches: [TerminalMuxSearchMatch] = [], identifiers = Set<String>()
            var issue = results.error.map(Self.boundedError)
            if currentSearchPlan(search, pane: pane) == nil {
                search.results[pane] = .init(search: results.search, matches: [], searchedRows: 0,
                    error: "This pane closed or changed before its search finished.")
                search.pending.remove(pane)
                state.search = search
                return true
            }
            if results.searchedRows < 0 { issue = "The server returned an invalid searched-row count." }
            else if issue == nil {
                for match in results.matches.prefix(Self.maximumMatchesPerPane) {
                    guard match.row >= 0, match.endRow >= match.row,
                          (0...65_535).contains(match.startColumn), (0...65_535).contains(match.endColumn),
                          match.endRow != match.row || match.endColumn >= match.startColumn,
                          identifiers.insert(match.id).inserted else {
                        issue = "The server returned invalid or duplicate match coordinates."; break
                    }
                    guard match.text.utf8.count <= Self.maximumLineBytes else {
                        issue = "A search result exceeded this device's text limit."; search.limitReached = true; break
                    }
                    guard remainingMatches > 0, match.text.utf8.count <= remainingBytes else {
                        search.limitReached = true; break
                    }
                    matches.append(match); remainingMatches -= 1; remainingBytes -= match.text.utf8.count
                }
                if results.matches.count > Self.maximumMatchesPerPane { search.limitReached = true }
            }
            // Only validated hits can accompany a partial result. A transport
            // or validation failure still discards the entire pane reply.
            let missingRows = issue == nil && results.missingRows == true
            if issue != nil { matches = [] }
            if missingRows { issue = "Some matched rows were no longer available. Search again for current output." }
            search.results[pane] = .init(search: results.search, matches: matches,
                searchedRows: max(0, results.searchedRows), error: issue, missingRows: missingRows)
            search.pending.remove(pane)
            if search.limitReached {
                search.issue = "The device's search-result limit was reached. Narrow the query or search fewer panes."
                search.pending.removeAll()
            }
            state.search = search
            return true
        }
    }

    public func deliver(context id: UUID, lines: [TerminalMuxContextLine], error: String? = nil) {
        update { state in
            guard var context = state.context, context.id == id, context.lines == nil else { return false }
            var problem = error.map(Self.boundedError), bytes = 0, previous: Int64?
            if let plan = context.plan, (try? inputRouting.validateNavigation(plan)) == nil {
                problem = "This pane changed before its surrounding rows could be read."
            }
            if problem == nil {
                if lines.count > context.rowCount || lines.count > Self.maximumContextLines {
                    problem = "The server returned too many context rows."
                } else {
                    for line in lines {
                        guard line.row >= context.firstRow, line.row - context.firstRow < Int64(context.rowCount),
                              previous == nil || line.row > previous!,
                              line.text.utf8.count <= Self.maximumLineBytes,
                              line.text.utf8.count <= Self.maximumContextTextBytes - bytes else {
                            problem = "The server returned invalid or oversized context rows."; break
                        }
                        previous = line.row; bytes += line.text.utf8.count
                    }
                }
            }
            context.lines = problem == nil ? lines : []; context.error = problem
            state.context = context
            return true
        }
    }

    private static func boundedError(_ text: String) -> String {
        text.utf8.count <= 512 ? text : "The server reported an oversized error message."
    }

    public func endQueries() {
        let (notify, snapshot, wake) = lock.withLock {
            queriesEnded = true
            shellCreationReview = nil; pendingShellCreation = nil; state.shellCreationIncarnation = nil
            if let creation = state.shellCreation, creation.pending {
                let uncertain = creation.outcome == .awaitingReply
                state.shellCreation?.outcome = .failed(reason: "The connection closed before confirmation.", uncertain: uncertain)
            }
            if let requested { state.rejectedNavigation = requested; self.requested = nil }
            let wake = inputRouting.discardPointersWithoutWaking()
            pendingSearch = nil; pendingContext = nil
            if state.search?.pending.isEmpty == false {
                state.search?.pending.removeAll(); state.search?.issue = "The connection closed before this search finished."
            }
            if state.context?.lines == nil {
                state.context?.lines = []; state.context?.error = "The connection closed before these rows arrived."
            }
            state.revision = UUID()
            return (observer, state, wake)
        }
        notify?(snapshot); wake?()
    }

    public func setWaker(_ waker: (@Sendable () -> Void)?) {
        lock.withLock { self.waker = waker }
        inputRouting.setPointerWaker(waker)
    }

    public func takeRequest() -> Int? {
        let (pane, notify, snapshot) = lock.withLock { () -> (Int?, (@Sendable (State) -> Void)?, State) in
            guard let plan = requested else { return (nil, nil, state) }
            requested = nil
            // The sole transport owns inventory and selection; it calls this
            // and selects synchronously, with no actor suspension in between.
            if !queriesEnded, state.visible,
               state.panes.contains(where: { $0.paneId == plan.paneID }),
               (try? inputRouting.validateNavigation(plan)) != nil {
                paneChoice = .taken
                return (plan.paneID, nil, state)
            }
            state.rejectedNavigation = plan; state.revision = UUID()
            return (nil, observer, state)
        }
        notify?(snapshot)
        return pane
    }

    public func publish(panes: [TerminalMuxPane]? = nil, shown: Int?) {
        let (notify, snapshot, read) = lock.withLock { () -> ((@Sendable (State) -> Void)?, State, (@Sendable (Bool) -> Void)?) in
            let hadUnread = !state.unread.isEmpty
            if let panes {
                let existing = Set(panes.map(\.paneId))
                for old in state.panes where !existing.contains(old.paneId) { removeQueryPane(old.paneId) }
                state.panes = panes
                state.unread.formIntersection(existing)
                state.waiting.formIntersection(existing)
                leftScreen = leftScreen.filter { existing.contains($0.key) }
            }
            _ = moveScreen(shown: shown, visible: state.visible)
            if shown != state.shown {
                state.paneTooLargeToView = false
                state.refusedFitPane = nil
            }
            state.shown = shown
            state.revision = UUID()
            return (observer, state, hadUnread && state.unread.isEmpty ? unreadObserver : nil)
        }
        notify?(snapshot)
        read?(false)
    }

    public func retitle(pane: Int, title: String) {
        let (notify, snapshot) = lock.withLock { () -> ((@Sendable (State) -> Void)?, State) in
            guard let index = state.panes.firstIndex(where: { $0.paneId == pane }) else { return (nil, state) }
            let old = state.panes[index]
            state.panes[index] = TerminalMuxPane(paneId: old.paneId, tabId: old.tabId, windowId: old.windowId,
                tabTitle: old.tabTitle, title: title, workspace: old.workspace, workingDir: old.workingDir,
                size: old.size, isActive: old.isActive, isZoomed: old.isZoomed)
            state.revision = UUID()
            return (observer, state)
        }
        notify?(snapshot)
    }

    public func remove(pane: Int) {
        let (notify, snapshot, read) = lock.withLock { () -> ((@Sendable (State) -> Void)?, State, (@Sendable (Bool) -> Void)?) in
            state.panes.removeAll { $0.paneId == pane }
            if state.shown == pane {
                state.shown = nil
                state.paneTooLargeToView = false
                state.refusedFitPane = nil
            }
            removeQueryPane(pane)
            if requested?.paneID == pane {
                state.rejectedNavigation = requested; requested = nil
            }
            let read = state.unread.remove(pane) != nil && state.unread.isEmpty
            state.waiting.remove(pane)
            leftScreen[pane] = nil
            state.revision = UUID()
            return (observer, state, read ? unreadObserver : nil)
        }
        notify?(snapshot)
        read?(false)
    }

    /// Called under lock; removal permanently expires this search's reference,
    /// even if the same numeric pane identifier appears in a later inventory.
    private func removeQueryPane(_ pane: Int) {
        if state.search?.panes.contains(pane) == true {
            state.search?.pending.remove(pane)
            state.search?.navigationPlans.removeValue(forKey: pane)
            // An answer accepted while this registration was current remains a
            // readable capture. No later reply or action may use its pane number.
            if state.search?.results[pane] == nil {
                state.search?.results[pane] = .init(search: 0, matches: [], searchedRows: 0,
                    error: "This pane closed before its search finished.")
            }
        }
        if state.context?.pane == pane {
            pendingContext = nil; state.context?.lines = []; state.context?.error = "This pane is no longer available."
        }
    }
}
