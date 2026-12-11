import Foundation

/// A queued change completes through the source's ordered model update. A
/// skipped request has no new update to wait for.
public enum TerminalResizeAdmission: Equatable, Sendable { case queued, busy, skipped }
public enum TerminalViewportResizeError: Error, Equatable, Sendable { case staleSource, retired }

/// One scene-owned, latest-value resize driver. Source can be the coordinator's
/// TerminalSource; keeping it generic also allows exact actor-independent tests.
/// No timers, per-layout task queue, optimistic model resize, or SSH retry exist.
/// A changed layout during a queued request replaces ONE pending proposal.
@MainActor
public final class TerminalViewportResize<Source: Equatable & Sendable> {
    public let source: Source
    public private(set) var applied: TerminalSessionGeometry
    public private(set) var isRetired = false
    public private(set) var isActive = true
    public var onFailure: (@MainActor (Error) -> Void)?
    public var isPending: Bool { flight != nil || desired != nil }

    private struct Flight {
        let id: UUID, geometry: TerminalSessionGeometry, progress: UInt64
        var started = false, admitted = false, completed = false
    }
    private let request: @Sendable (TerminalSessionGeometry) async throws -> TerminalResizeAdmission
    private var desired: TerminalSessionGeometry?
    private var flight: Flight?
    private var worker: Task<Void, Never>?
    private var waitingForProgress = false
    private var needsRefocusLayout = false
    private var progress: UInt64 = 0

    public init(source: Source, initial: TerminalSessionGeometry,
                request: @escaping @Sendable (TerminalSessionGeometry) async throws -> TerminalResizeAdmission) {
        self.source = source; applied = initial; self.request = request
    }

    /// Synchronous UI entry: a layout storm changes one value, not task count.
    public func propose(_ geometry: TerminalSessionGeometry, source: Source) throws {
        try validate(source)
        guard isActive else { return }
        // Even a repeat of the in-flight size is the latest layout. A different
        // mux size can settle that request before this layout has been applied.
        desired = flight == nil && !needsRefocusLayout && geometry == applied ? nil : geometry
        drive()
    }

    /// Losing focus drops unsent layouts. An already-admitted transport call
    /// still owns its resources until it returns, and an eventual model update
    /// still records actual geometry; neither can replay a hidden proposal.
    public func setActive(_ active: Bool, source: Source) throws {
        try validate(source)
        guard isActive != active else { return }
        isActive = active
        if !active {
            // The transport may still apply a request that started in the old
            // focus interval. Recheck even an unchanged layout on return.
            if let flight, flight.started, !flight.completed { needsRefocusLayout = true }
            desired = nil; flight = nil; waitingForProgress = false
        } else { drive() }
    }

    /// Call only after the canonical model has consumed the corresponding
    /// source-bound update. It may race the request's asynchronous return.
    /// A mux pane can take someone else's size before, or instead of, the one
    /// asked for. That settles the request too: waiting for the asked size
    /// would hold every later layout behind one that may never arrive.
    public func didApply(_ geometry: TerminalSessionGeometry, source: Source) throws {
        try validate(source)
        applied = geometry
        if flight?.started == true { flight?.completed = true }
        if flight?.admitted == true, flight?.completed == true { flight = nil }
        signalProgress()
    }

    /// Allows one retry after a real service turn reports completion/progress.
    /// Never call this from a timer or a layout callback to defeat backpressure.
    public func serviceProgress(source: Source) throws {
        try validate(source)
        signalProgress()
    }

    private func signalProgress() {
        // Only equality with a flight's captured value matters. Wrapping cannot
        // alias in practice without 2^64 real service events during one request.
        progress &+= 1
        waitingForProgress = false
        drive()
    }

    private func validate(_ source: Source) throws {
        guard source == self.source else { throw TerminalViewportResizeError.staleSource }
        guard !isRetired else { throw TerminalViewportResizeError.retired }
    }

    private func drive() {
        guard !isRetired, isActive, worker == nil, flight == nil, !waitingForProgress,
              let geometry = desired else { return }
        if geometry == applied, !needsRefocusLayout { desired = nil; return }
        desired = nil
        let id = UUID(), capturedProgress = progress, request = self.request
        flight = Flight(id: id, geometry: geometry, progress: capturedProgress)
        worker = Task { [weak self] in
            guard self?.startAdmission(id: id) == true else {
                self?.settle(id: id, result: .success(.skipped))
                return
            }
            let result: Result<TerminalResizeAdmission, Error>
            do { result = .success(try await request(geometry)) }
            catch { result = .failure(error) }
            self?.settle(id: id, result: result)
        }
    }

    private func startAdmission(id: UUID) -> Bool {
        guard !Task.isCancelled, isActive, let flight, flight.id == id,
              needsRefocusLayout || flight.geometry != applied else { return false }
        if let desired {
            guard desired == flight.geometry else { return false }
            self.desired = nil
        }
        self.flight?.started = true
        return true
    }

    private func settle(id: UUID, result: Result<TerminalResizeAdmission, Error>) {
        worker = nil
        guard !isRetired else { return }
        guard let owned = flight, owned.id == id else { drive(); return }
        switch result {
        case .success(.queued):
            needsRefocusLayout = false
            flight?.admitted = true
            if owned.completed { flight = nil }
        case .success(.busy):
            flight = nil
            // A newer proposal supersedes the refused one. Keep the old value
            // only if no newer layout arrived, including a return to applied.
            if desired == nil { desired = owned.geometry }
            waitingForProgress = progress == owned.progress
        case .success(.skipped):
            flight = nil
            if owned.started { needsRefocusLayout = false }
        case .failure(let error):
            isRetired = true; flight = nil; desired = nil
            onFailure?(error)
            return
        }
        drive()
    }

    /// Retire synchronously before a scene/connection can change. A queued SSH
    /// resize is not undone; its owning connection still has to settle/close.
    public func retire() {
        guard !isRetired else { return }
        isRetired = true; desired = nil; flight = nil; onFailure = nil
        worker?.cancel()
    }

    /// Joins the one native-admission call, not the remote terminal's geometry.
    public func waitUntilSettled() async { if let worker { await worker.value } }
}
