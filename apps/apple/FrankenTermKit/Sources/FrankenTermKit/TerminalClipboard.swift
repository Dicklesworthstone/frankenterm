import Foundation

public enum TerminalClipboardError: Error, Equatable, Sendable, LocalizedError {
    case invalidGeometry, capacity, invalidRange, emptySelection, pendingInput, unavailable
    public var errorDescription: String? {
        switch self {
        case .invalidGeometry: "The terminal snapshot could not be validated."
        case .capacity: "This viewport is too large to copy. Select a smaller viewport."
        case .invalidRange: "The selected text range is no longer valid."
        case .emptySelection: "Select some output to copy."
        case .pendingInput: "Finish text composition or resolve the terminal's pending input before selecting output."
        case .unavailable: "The terminal is updating. Try again after its update finishes."
        }
    }
}

/// An immutable, bounded selection document, never a terminal parser or input
/// source. Its producer supplies canonical cell positions; Unicode display
/// width is not recalculated. Concealed cells are replaced before retention.
/// Canonical soft-wrap boundaries are joined only within one coherent capture.
/// Rows without that metadata remain separate; text length never implies a wrap.
public struct TerminalCopyDocument: Sendable, CustomDebugStringConvertible {
    public struct Cell: Sendable {
        public let column: Int, width: Int, text: String, concealed: Bool
        public init(column: Int, width: Int, text: String, concealed: Bool = false) {
            self.column = column; self.width = width; self.text = text; self.concealed = concealed
        }
    }
    public let text: String
    public let physicalRows: Int
    private let atomicRanges: [NSRange]
    public var debugDescription: String { "TerminalCopyDocument([redacted])" }
    public var utf8Bytes: Int { text.utf8.count }
    public var utf16Count: Int { text.utf16.count }

    public init(rows: [[Cell]], columns: Int, maximumUTF8Bytes: Int = 131_072) throws {
        guard (1...512).contains(rows.count) else { throw TerminalClipboardError.invalidGeometry }
        try self.init(rows: rows, columns: columns, joinsPrevious: Array(repeating: false, count: rows.count),
                      maximumUTF8Bytes: maximumUTF8Bytes)
    }

    /// Copy one validated semantic viewport. The frame supplies source and
    /// geometry witnesses together with canonical soft-wrap metadata, so a
    /// wrapped command or URL stays one line while real newlines remain intact.
    public init(frame: TerminalRenderFrame, maximumUTF8Bytes: Int = 131_072) throws {
        guard frame.flags & 8 == 0 else { throw TerminalClipboardError.unavailable }
        guard frame.lines.count == frame.rows, (1...512).contains(frame.rows) else {
            throw TerminalClipboardError.invalidGeometry
        }
        let joins = frame.lines.indices.map { index in
            index > 0 && frame.lines[index - 1].joins(frame.lines[index], columns: frame.columns)
        }
        try self.init(rows: frame.lines.map { row in
            row.cells.map { Cell(column: $0.column, width: $0.width, text: $0.text, concealed: $0.invisible) }
        }, columns: frame.columns, joinsPrevious: joins, maximumUTF8Bytes: maximumUTF8Bytes)
    }

    private init(rows: [[Cell]], columns: Int, joinsPrevious: [Bool], maximumUTF8Bytes: Int) throws {
        guard (1...512).contains(columns), (1...512).contains(rows.count),
              rows.count <= 65_536 / columns, joinsPrevious.count == rows.count else {
            throw TerminalClipboardError.invalidGeometry
        }
        guard (1...131_072).contains(maximumUTF8Bytes) else { throw TerminalClipboardError.capacity }
        var result = "", ranges: [NSRange] = [], usedBytes = 0, usedUTF16 = 0
        var cells = 0
        for (rowIndex, row) in rows.enumerated() {
            guard row.count <= columns, row.count <= 65_536 - cells else { throw TerminalClipboardError.capacity }
            cells += row.count
            if rowIndex > 0 && !joinsPrevious[rowIndex] {
                guard usedBytes < maximumUTF8Bytes else { throw TerminalClipboardError.capacity }
                result.append("\n"); usedBytes += 1; usedUTF16 += 1
            }
            var column = 0
            for cell in row {
                guard cell.column >= column, cell.column < columns, (1...2).contains(cell.width),
                      cell.width <= columns - cell.column else { throw TerminalClipboardError.invalidGeometry }
                guard cell.text.utf8.count <= 4096 else { throw TerminalClipboardError.capacity }
                guard !cell.text.unicodeScalars.contains(where: {
                    $0.value < 32 || (127...159).contains($0.value)
                }) else { throw TerminalClipboardError.invalidGeometry }
                let gap = cell.column - column
                let value = cell.concealed || cell.text.isEmpty ? String(repeating: " ", count: cell.width) : cell.text
                let count = value.utf8.count
                guard gap <= maximumUTF8Bytes - usedBytes,
                      count <= maximumUTF8Bytes - usedBytes - gap else { throw TerminalClipboardError.capacity }
                result.append(String(repeating: " ", count: gap)); usedBytes += gap; usedUTF16 += gap
                // A canonical cell is indivisible for copying, even when its
                // grapheme uses many UTF-16 units or Core Text glyphs. Masked
                // whitespace is not atomic: it contains no original text.
                if !cell.concealed, !cell.text.isEmpty {
                    ranges.append(NSRange(location: usedUTF16, length: value.utf16.count))
                }
                result.append(value); usedBytes += count; usedUTF16 += value.utf16.count
                column = cell.column + cell.width
            }
            // Preserve represented trailing blanks. Unrepresented right-margin
            // cells add no text, and a width-two grapheme is not duplicated.
        }
        text = result; atomicRanges = ranges; physicalRows = rows.count
    }

    /// NSTextView/UITextView offsets are UTF-16, not byte or grid coordinates.
    /// Expand a partially selected canonical cell rather than copying half an
    /// emoji, combining sequence, or source-owned grapheme. Bounds precede sums.
    public func normalizedRange(_ range: NSRange) throws -> NSRange {
        let length = utf16Count
        guard range.location >= 0, range.length >= 0, range.location <= length,
              range.length <= length - range.location else { throw TerminalClipboardError.invalidRange }
        guard range.length > 0 else { throw TerminalClipboardError.emptySelection }
        var start = range.location, end = start + range.length
        func firstEnding(after position: Int) -> Int {
            var low = 0, high = atomicRanges.count
            while low < high {
                let middle = low + (high - low) / 2, value = atomicRanges[middle]
                if value.location + value.length <= position { low = middle + 1 } else { high = middle }
            }
            return low
        }
        let first = firstEnding(after: start)
        if first < atomicRanges.count {
            let cell = atomicRanges[first]
            if cell.location < end { start = min(start, cell.location) }
        }
        let last = firstEnding(after: end - 1)
        if last < atomicRanges.count {
            let cell = atomicRanges[last]
            if cell.location < end { end = max(end, cell.location + cell.length) }
        }
        return NSRange(location: start, length: end - start)
    }

    public func selectedText(in range: NSRange) throws -> String {
        let normalized = try normalizedRange(range)
        return (text as NSString).substring(with: normalized)
    }
}

/// A single-use local decision. The destination is the immutable responder
/// witness captured on offer, not whatever machine happens to be selected later.
/// No text is retained after confirm/cancel/retirement. Even failed confirmation
/// consumes the local decision; a new native paste action must offer a fresh one.
@MainActor
public final class TerminalClipboardReview<Destination: Equatable & Sendable>: CustomDebugStringConvertible {
    public struct Candidate: Sendable {
        public let id: UUID, destination: Destination, text: String
    }
    public private(set) var candidate: Candidate?
    public nonisolated var debugDescription: String { "TerminalClipboardReview([redacted])" }
    public init() {}

    public func offer(id: UUID, destination: Destination, text: String) throws {
        guard candidate == nil else { throw TerminalClipboardError.unavailable }
        guard !text.isEmpty else { throw TerminalClipboardError.emptySelection }
        guard text.utf8.count <= 32_768 else { throw TerminalClipboardError.capacity }
        guard !text.unicodeScalars.contains(where: {
            ($0.value < 32 && ![9, 10, 13].contains($0.value)) || (127...159).contains($0.value)
        }) else { throw TerminalClipboardError.invalidGeometry }
        candidate = Candidate(id: id, destination: destination, text: text)
    }
    public func cancel(id: UUID) {
        if candidate?.id == id { candidate = nil }
    }
    public func retire() { candidate = nil }
    public func confirm(id: UUID, destination: Destination,
                        admit: (Candidate) throws -> Void) throws {
        guard let candidate, candidate.id == id, candidate.destination == destination else {
            throw TerminalClipboardError.unavailable
        }
        // Clear BEFORE invoking client code: reentry cannot confirm twice, and
        // neither failure nor a reentrant new offer revives this old decision.
        self.candidate = nil
        try admit(candidate)
    }
}

/// Exact identity of a live terminal session and active mux pane visit.
/// An explicit user-initiated in-flight paste preserved across a transient
/// `.active -> .inactive -> .active` system permission alert ("Allow Paste")
/// may ONLY be delivered when every component matches identically.
public struct TerminalSessionIdentity: Hashable, Sendable {
    public let sessionIncarnation: UUID
    public let paneID: Int?
    public let muxDestination: TerminalMuxInputRouting.Destination?

    public init(
        sessionIncarnation: UUID,
        paneID: Int? = nil,
        muxDestination: TerminalMuxInputRouting.Destination? = nil
    ) {
        self.sessionIncarnation = sessionIncarnation
        self.paneID = paneID ?? muxDestination?.paneID
        self.muxDestination = muxDestination
    }
}

/// Scene lifecycle phases relevant to narrow in-flight paste preservation.
public enum TerminalSceneLifecyclePhase: Equatable, Sendable {
    case active
    case inactive
    case background
}

/// Narrow, security-preserving gate for an explicit user-initiated in-flight
/// paste across iOS's transient `.active -> .inactive -> .active` "Allow Paste"
/// system permission alert.
///
/// Security invariants:
/// - `sceneActivityGeneration` still rotates on EVERY `.active <-> .inactive`
///   and `.background` transition so general delayed keyboard taps always
///   cancel immediately on `.inactive`.
/// - Preserves at most ONE explicit user-initiated paste bound to an exact
///   `TerminalSessionIdentity` (pane ID + session incarnation) within a tight
///   timeout (<= 10 seconds).
/// - Immediately cancels on `.background`, on active pane/session change, on
///   explicit cancellation, or once the timeout elapses.
@MainActor
public final class TerminalInFlightPasteGate: CustomDebugStringConvertible {
    public static let defaultTimeout: Duration = .seconds(10)
    public static let maximumTimeout: Duration = .seconds(10)

    public struct PendingPaste: Equatable, Sendable {
        public let id: UUID
        public let identity: TerminalSessionIdentity
        public let text: String
        public let expiresAt: ContinuousClock.Instant
    }

    public private(set) var pending: PendingPaste?
    public private(set) var phase: TerminalSceneLifecyclePhase = .active
    /// Rotates on every phase transition so general delayed keyboard taps
    /// cannot survive `.inactive`.
    public private(set) var sceneActivityGeneration = UUID()
    public nonisolated var debugDescription: String { "TerminalInFlightPasteGate([redacted])" }

    private let timeout: Duration
    private var worker: (id: UUID, task: Task<Void, Never>)?

    public init() {
        self.timeout = Self.defaultTimeout
    }

    public init(timeout: Duration) throws {
        guard timeout > .zero, timeout <= Self.maximumTimeout else {
            throw TerminalClipboardError.invalidRange
        }
        self.timeout = timeout
    }

    /// Capture an explicit user-initiated paste bound to `identity`.
    /// Validates text bounds and control characters identically to
    /// `TerminalClipboardReview`. Refuses to overwrite an unexpired paste.
    @discardableResult
    public func begin(
        text: String,
        identity: TerminalSessionIdentity,
        now: ContinuousClock.Instant = ContinuousClock.now
    ) throws -> UUID {
        expireIfNeeded(now: now)
        guard phase != .background else { throw TerminalClipboardError.unavailable }
        guard pending == nil else { throw TerminalClipboardError.unavailable }
        guard !text.isEmpty else { throw TerminalClipboardError.emptySelection }
        guard text.utf8.count <= 32_768 else { throw TerminalClipboardError.capacity }
        guard !text.unicodeScalars.contains(where: {
            ($0.value < 32 && ![9, 10, 13].contains($0.value)) || (127...159).contains($0.value)
        }) else { throw TerminalClipboardError.invalidGeometry }
        let id = UUID()
        pending = PendingPaste(
            id: id,
            identity: identity,
            text: text,
            expiresAt: now.advanced(by: timeout)
        )
        return id
    }

    /// A cancelled keyboard activation may still be unwinding when the user
    /// retries. Join it before activating again, even on the same pane visit.
    public func begin(text: String, identity: TerminalSessionIdentity,
                      resume: @escaping @MainActor (UUID) async -> Void) throws {
        let id = try begin(text: text, identity: identity)
        let previous = worker?.task
        let task = Task { @MainActor [weak self] in
            await previous?.value
            guard let self else { return }
            defer {
                if self.pending?.id == id { self.pending = nil }
                if self.worker?.id == id { self.worker = nil }
            }
            guard !Task.isCancelled, self.pending?.id == id,
                  self.hasPendingPaste(for: identity) else { return }
            await resume(id)
        }
        worker = (id, task)
    }

    /// Teardown joins the most recent worker, including any cancelled
    /// predecessor it is waiting on.
    public func waitForResume() async {
        while let worker { await worker.task.value }
    }

    /// Transition the scene lifecycle phase.
    /// - `.inactive`: rotates `sceneActivityGeneration` (cancelling general
    ///   delayed taps) while preserving an unexpired in-flight paste.
    /// - `.background`: rotates `sceneActivityGeneration` AND immediately
    ///   cancels any pending paste.
    /// - `.active`: rotates `sceneActivityGeneration` and expires stale pastes.
    public func setPhase(
        _ newPhase: TerminalSceneLifecyclePhase,
        now: ContinuousClock.Instant = ContinuousClock.now
    ) {
        if phase != newPhase {
            sceneActivityGeneration = UUID()
        }
        phase = newPhase
        switch newPhase {
        case .background:
            cancel()
        case .inactive, .active:
            expireIfNeeded(now: now)
        }
    }

    /// Notify that the active session/pane identity changed. Any pending paste
    /// targeting a different identity is immediately cancelled.
    public func activeIdentityChanged(_ current: TerminalSessionIdentity?) {
        guard let pending else { return }
        if current != pending.identity {
            cancel()
        }
    }

    /// Immediately cancel any pending in-flight paste.
    public func cancel() {
        pending = nil
        worker?.task.cancel()
    }

    /// Keyboard activation can outlive the deadline. A new paste must not
    /// depend on the old worker waking up to discard an expired request.
    public var isWaiting: Bool {
        expireIfNeeded(now: .now)
        return pending != nil
    }

    /// Returns whether an unexpired pending paste matches `identity`.
    public func hasPendingPaste(
        for identity: TerminalSessionIdentity,
        now: ContinuousClock.Instant = ContinuousClock.now
    ) -> Bool {
        expireIfNeeded(now: now)
        return pending?.identity == identity
    }

    /// Single-use consumption: returns the pending paste text ONLY when the
    /// scene is `.active`, `currentIdentity` matches identically, and `now` is
    /// strictly before `expiresAt`. Asynchronous callers must present the
    /// worker's ID, even when two requests target the same visit.
    public func takeReadyPaste(
        for currentIdentity: TerminalSessionIdentity,
        requestID: UUID? = nil,
        now: ContinuousClock.Instant = ContinuousClock.now
    ) -> String? {
        guard let current = pending else { return nil }
        if let requestID {
            guard requestID == current.id else { return nil }
        } else if worker?.id == current.id {
            return nil
        }
        guard now < current.expiresAt, current.identity == currentIdentity else {
            cancel()
            return nil
        }
        guard phase == .active else {
            return nil
        }
        pending = nil
        return current.text
    }

    private func expireIfNeeded(now: ContinuousClock.Instant) {
        if let current = pending, now >= current.expiresAt {
            cancel()
        }
    }
}
