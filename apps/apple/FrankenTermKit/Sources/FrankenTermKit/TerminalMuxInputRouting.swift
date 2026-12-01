import Foundation

/// Input ownership inside one authenticated mux connection. A local registration
/// survives title, geometry and ordering changes; an observed removal retires it.
/// This is NOT a server-provided birth identifier. The wire protocol must supply
/// one before unobserved numeric-ID reuse can be distinguished.
public final class TerminalMuxInputRouting: @unchecked Sendable {
    public struct Destination: Hashable, Sendable {
        public let paneID: Int
        fileprivate let owner: UUID, registration: UUID, visit: UUID
    }
    /// A frozen navigation candidate, not input authority. Both the source visit
    /// and the target registration must still exist when the handoff completes.
    /// The inventory witness prevents a drag from acquiring a new neighbour.
    public struct NavigationPlan: Equatable, Sendable {
        public let paneID: Int
        fileprivate let owner: UUID, registration: UUID
        /// Only relative navigation depends on the pane ring's ordering.
        fileprivate let inventory: UUID?
        fileprivate let source: Destination?
    }
    public enum PointerAction: Equatable, Sendable {
        case click(column: Int, row: Int)
        case wheel(steps: Int, column: Int, row: Int)
        case button(TerminalPointerPhase, TerminalPointerButton, gesture: UUID,
                    column: Int, row: Int, modifiers: TerminalKeyModifiers)
    }
    /// A gesture belongs to the exact displayed visit, not a mutable pane ID.
    /// Unlike admitted text, unsent gestures are cancelled when that visit ends.
    public struct PointerInput: Equatable, Sendable {
        public let destination: Destination
        public let action: PointerAction
        public let gestureToken: UInt64
        init(destination: Destination, action: PointerAction, gestureToken: UInt64 = 0) {
            self.destination = destination; self.action = action; self.gestureToken = gestureToken
        }
        public var isRelease: Bool {
            if case .button(.up, _, _, _, _, _) = action { return true }
            return false
        }
    }
    public static let maximumPendingPointers = 8
    public static let maximumWheelSteps = 64
    public static let wheelStepsPerTurn = 8
    public struct State: Equatable, Sendable {
        public let revision: UInt64
        public let destination: Destination?
        /// A complete output event for this visit reached the canonical model.
        /// The native responder still needs its own rendered-caret permission.
        public let ready: Bool
        public let retired: Bool
    }
    private let lock = NSLock()
    /// Viewing readiness is independent of input permission. A view-only
    /// connection can navigate and consume frames without admitting effects.
    public let permitsInput: Bool
    private let owner = UUID()
    private var registrations: [Int: UUID] = [:]
    private var paneOrder: [Int] = []
    private var inventory = UUID()
    private var destination: Destination?
    private var ready = false, retired = false
    private var revision: UInt64 = 0
    private var observer: (@Sendable (State) -> Void)?
    private var pointers: [PointerInput] = []
    private struct HeldPointer {
        let destination: Destination, gesture: UUID, button: TerminalPointerButton
        let token: UInt64
        var column: Int, row: Int, modifiers: TerminalKeyModifiers
        var dispatched = false, ending = false
        var previous: (column: Int, row: Int, modifiers: TerminalKeyModifiers)?
    }
    private var heldPointer: HeldPointer?
    private var pointerAdmissionClosed = false
    private var pointerSerial: UInt64 = 0
    private var pointerWaker: (@Sendable () -> Void)?
    private static let maximumPanes = 4096

    public init(permitsInput: Bool = true) { self.permitsInput = permitsInput }
    public var current: State { lock.withLock { snapshot() } }
    private func snapshot() -> State {
        State(revision: revision, destination: destination, ready: ready, retired: retired)
    }
    /// Observer callbacks run outside the lock and can arrive out of order.
    /// A UI executor must reject a snapshot older than current.revision.
    public func observe(_ handler: @escaping @Sendable (State) -> Void) {
        let state = lock.withLock { observer = handler; return snapshot() }
        handler(state)
    }
    public func removeObserver() { lock.withLock { observer = nil } }

    /// Install the existing coalescing transport signal, not a task-per-gesture.
    public func setPointerWaker(_ handler: (@Sendable () -> Void)?) {
        let wake = lock.withLock { () -> (@Sendable () -> Void)? in
            guard !retired else { return nil }
            pointerWaker = handler
            return pointers.isEmpty ? nil : handler
        }
        wake?()
    }
    public var hasPendingPointers: Bool { lock.withLock { !pointers.isEmpty } }
    public var pendingPointerCount: Int { lock.withLock { pointers.count } }

    /// Called synchronously by a source-matching native view. No route is looked
    /// up here on behalf of an old callback: it must supply its captured visit.
    /// Only adjacent, same-cell, same-direction wheel operations coalesce;
    /// clicks and reversals keep their order. A full queue rejects new input.
    @discardableResult
    public func enqueuePointer(_ action: PointerAction, destination selected: Destination) throws -> Bool {
        let admission = try admitPointer(action, destination: selected)
        admission.wake?()
        return admission.accepted
    }

    /// The control owner holds its visibility/mouse-mode lock through this
    /// admission. Return the wake rather than invoking it under either lock:
    /// hide or mode changes cannot slip between the guard and queue mutation,
    /// and a reentrant notification cannot deadlock the control owner.
    func admitPointer(_ action: PointerAction, destination selected: Destination)
        throws -> (accepted: Bool, wake: (@Sendable () -> Void)?) {
        guard permitsInput else { throw TerminalInputError.unavailable }
        let column: Int, row: Int
        switch action {
        case .click(let x, let y): column = x; row = y
        case .wheel(let steps, let x, let y):
            guard (-Self.maximumWheelSteps...Self.maximumWheelSteps).contains(steps) else {
                throw TerminalInputError.invalidLimits
            }
            if steps == 0 { return (false, nil) }
            column = x; row = y
        case .button(_, _, _, let x, let y, let modifiers):
            guard modifiers.rawValue & ~UInt8(31) == 0 else { throw TerminalInputError.invalidLimits }
            column = x; row = y
        }
        guard (0..<512).contains(column), (0..<512).contains(row) else { throw TerminalInputError.invalidLimits }
        let wake = try lock.withLock { () -> (@Sendable () -> Void)? in
            guard !retired, !pointerAdmissionClosed, selected.owner == owner,
                  registrations[selected.paneID] == selected.registration else { throw TerminalInputError.stale }
            if case .button(let phase, let button, let gesture, let x, let y, let modifiers) = action {
                if phase == .up {
                    guard var held = heldPointer, held.destination == selected, held.gesture == gesture,
                          held.button == button else { throw TerminalInputError.stale }
                    if held.ending { return pointerWaker }
                    held.ending = true; heldPointer = held
                    // One queue slot was reserved at press admission.
                    pointers.append(PointerInput(destination: selected, action: action, gestureToken: held.token))
                    return pointerWaker
                }
                guard ready, destination == selected else { throw TerminalInputError.stale }
                if phase == .down {
                    guard heldPointer == nil else { throw TerminalInputError.unavailable }
                    guard pointers.count + 2 <= Self.maximumPendingPointers else { throw TerminalInputError.capacity }
                    guard pointerSerial < UInt64.max else { throw TerminalInputError.sequenceExhausted }
                    pointerSerial += 1
                    heldPointer = HeldPointer(destination: selected, gesture: gesture, button: button, token: pointerSerial,
                                              column: x, row: y, modifiers: modifiers)
                } else {
                    guard let held = heldPointer, held.destination == selected, held.gesture == gesture,
                          held.button == button, !held.ending else { throw TerminalInputError.stale }
                    if let last = pointers.last, last.destination == selected,
                       case .button(.move, _, let previous, _, _, _) = last.action, previous == gesture {
                        pointers[pointers.count - 1] = PointerInput(destination: selected, action: action, gestureToken: held.token)
                        return pointerWaker
                    }
                    guard pointers.count < Self.maximumPendingPointers - 1 else { throw TerminalInputError.capacity }
                }
                pointers.append(PointerInput(destination: selected, action: action, gestureToken: heldPointer!.token))
                return pointerWaker
            }
            guard ready, destination == selected else { throw TerminalInputError.stale }
            guard heldPointer == nil else { throw TerminalInputError.unavailable }
            if case .wheel(let steps, let x, let y) = action,
               let last = pointers.last, last.destination == selected,
               case .wheel(let previous, let oldX, let oldY) = last.action,
               oldX == x, oldY == y, (previous > 0) == (steps > 0),
               (-Self.maximumWheelSteps...Self.maximumWheelSteps).contains(previous + steps) {
                pointers[pointers.count - 1] = PointerInput(destination: selected,
                    action: .wheel(steps: previous + steps, column: x, row: y))
            } else {
                let reserved = heldPointer?.ending == false ? 1 : 0
                guard pointers.count < Self.maximumPendingPointers - reserved else { throw TerminalInputError.capacity }
                pointers.append(PointerInput(destination: selected, action: action))
            }
            return pointerWaker
        }
        return (true, wake)
    }

    /// The sole transport takes one operation only AFTER prior protocol egress
    /// drains. No await may intervene between taking it and encoding that exact
    /// target. A throwing/ambiguous encode is never retried automatically.
    /// Wheel batches are split without moving a later click ahead of their tail.
    public func takePointer() -> PointerInput? {
        lock.withLock {
            guard permitsInput, !retired else {
                pointers.removeAll(); heldPointer = nil; return nil
            }
            guard let first = pointers.first else { return nil }
            guard registrations[first.destination.paneID] == first.destination.registration else {
                pointers.removeAll(); heldPointer = nil; return nil
            }
            guard first.isRelease || (ready && first.destination == destination) else {
                cancelPointersLocked()
                return nil
            }
            if case .wheel(let steps, let column, let row) = first.action,
               steps > Self.wheelStepsPerTurn || steps < -Self.wheelStepsPerTurn {
                let taken = steps > 0 ? Self.wheelStepsPerTurn : -Self.wheelStepsPerTurn
                pointers[0] = PointerInput(destination: first.destination,
                    action: .wheel(steps: steps - taken, column: column, row: row))
                return PointerInput(destination: first.destination,
                    action: .wheel(steps: taken, column: column, row: row))
            }
            pointers.removeFirst()
            if case .button(let phase, _, let gesture, let column, let row, let modifiers) = first.action,
               var held = heldPointer, held.gesture == gesture {
                if phase == .up { heldPointer = nil }
                else {
                    held.previous = phase == .move ? (held.column, held.row, held.modifiers) : nil
                    held.dispatched = true; held.column = column; held.row = row; held.modifiers = modifiers
                    heldPointer = held
                }
            }
            return first
        }
    }

    /// The native bridge guarantees these rejections admitted no new effect.
    /// A rejected Down owns no remote button; a rejected Move still owes the
    /// release reserved by its earlier accepted Down. Never retry either phase.
    public func rejectedPointer(_ event: PointerInput) {
        let wake = lock.withLock { () -> (@Sendable () -> Void)? in
            guard case .button(let phase, _, let gesture, _, _, _) = event.action,
                  var held = heldPointer, held.destination == event.destination,
                  held.token == event.gestureToken, held.gesture == gesture else { return nil }
            if phase == .down {
                pointers.removeAll {
                    if case .button(_, _, let queued, _, _, _) = $0.action {
                        return $0.destination == event.destination && queued == gesture
                    }
                    return false
                }
                heldPointer = nil
                return nil
            }
            if let previous = held.previous {
                held.column = previous.column; held.row = previous.row; held.modifiers = previous.modifiers
                held.previous = nil; heldPointer = held
            }
            cancelPointersLocked()
            return pointers.isEmpty ? nil : pointerWaker
        }
        wake?()
    }

    /// Hiding, opening an inspection or changing geometry cancels only unsent
    /// gestures. It cannot retract bytes already accepted by the native writer.
    public func discardPointers() {
        let wake = discardPointersWithoutWaking()
        wake?()
    }

    /// Control may hold its own lock; it invokes the returned coalescing wake
    /// only after unlocking, so cleanup admission cannot reenter either owner.
    func discardPointersWithoutWaking() -> (@Sendable () -> Void)? {
        lock.withLock {
            cancelPointersLocked()
            return pointers.isEmpty ? nil : pointerWaker
        }
    }

    func cancelPointer(gesture: UUID, destination selected: Destination) -> (@Sendable () -> Void)? {
        lock.withLock {
            guard let held = heldPointer, held.gesture == gesture, held.destination == selected else { return nil }
            cancelPointersLocked()
            return pointerWaker
        }
    }

    private func cancelPointersLocked() {
        pointers.removeAll()
        guard var held = heldPointer, held.dispatched,
              registrations[held.destination.paneID] == held.destination.registration else {
            heldPointer = nil; return
        }
        held.ending = true; heldPointer = held
        pointers.append(PointerInput(destination: held.destination,
            action: .button(.up, held.button, gesture: held.gesture,
                            column: held.column, row: held.row, modifiers: held.modifiers), gestureToken: held.token))
    }

    /// Close owns this one cleanup before retiring routing. Unsent presses are
    /// cancelled; an admitted press retains its original registration and visit.
    public func takePointerForClose() -> PointerInput? {
        lock.withLock {
            pointerAdmissionClosed = true
            cancelPointersLocked()
            let cleanup = pointers.first
            pointers.removeAll(); heldPointer = nil
            return cleanup
        }
    }

    /// Validate the whole bounded inventory before replacing registrations.
    /// The transport calls this before publishing the same inventory to the UI.
    public func replaceInventory(_ panes: [Int]) throws {
        guard panes.count <= Self.maximumPanes, panes.allSatisfy({ $0 >= 0 }),
              Set(panes).count == panes.count else { throw TerminalInputError.invalidIdentity }
        let notification = try lock.withLock { () -> ((@Sendable (State) -> Void)?, State)? in
            guard !retired else { throw TerminalInputError.unavailable }
            var next: [Int: UUID] = [:]
            for pane in panes { next[pane] = registrations[pane] ?? UUID() }
            registrations = next
            if let held = heldPointer, next[held.destination.paneID] != held.destination.registration {
                cancelPointersLocked()
            }
            if paneOrder != panes { paneOrder = panes; inventory = UUID() }
            guard let selected = destination, next[selected.paneID] != selected.registration else { return nil }
            destination = nil; ready = false; cancelPointersLocked()
            return advance()
        }
        if let (handler, state) = notification { handler?(state) }
    }
    public func remove(pane: Int) {
        let notification = lock.withLock { () -> ((@Sendable (State) -> Void)?, State)? in
            if registrations.removeValue(forKey: pane) != nil {
                paneOrder.removeAll { $0 == pane }; inventory = UUID()
            }
            if heldPointer?.destination.paneID == pane { cancelPointersLocked() }
            guard !retired, destination?.paneID == pane else { return nil }
            destination = nil; ready = false; cancelPointersLocked()
            return advance()
        }
        if let (handler, state) = notification { handler?(state) }
    }

    /// Circular movement is confined to this machine. An empty, one-pane, or
    /// missing-selection ring has no neighbour, never an implicit machine move.
    public func navigation(forward: Bool) throws -> NavigationPlan? {
        try lock.withLock {
            guard !retired else { throw TerminalInputError.unavailable }
            guard paneOrder.count > 1, let source = destination,
                  let index = paneOrder.firstIndex(of: source.paneID) else { return nil }
            let next = (index + (forward ? 1 : paneOrder.count - 1)) % paneOrder.count
            return try navigationLocked(pane: paneOrder[next], requiringStableInventory: true)
        }
    }

    /// Capture a picker's exact target before any async keyboard work. Unrelated
    /// additions, removals and reordering cannot change that selected identity.
    public func navigation(pane: Int) throws -> NavigationPlan {
        try lock.withLock { try navigationLocked(pane: pane, requiringStableInventory: false) }
    }
    private func navigationLocked(pane: Int, requiringStableInventory: Bool) throws -> NavigationPlan {
        guard !retired, let registration = registrations[pane] else { throw TerminalInputError.unavailable }
        // An empty source has no visit UUID. Keep the inventory witness so
        // nil -> another pane -> removed cannot revive its earlier choice.
        let keepInventory = requiringStableInventory || destination == nil
        return NavigationPlan(paneID: pane, owner: owner, registration: registration,
                              inventory: keepInventory ? inventory : nil, source: destination)
    }

    /// Check again after keyboard settlement and when the sole transport takes
    /// the request. A -> B -> A, removal/reuse and a new connection invalidate
    /// every choice; reordering also expires relative movement. No input grant.
    public func validateNavigation(_ plan: NavigationPlan) throws {
        try lock.withLock {
            guard !retired, plan.owner == owner, plan.inventory == nil || plan.inventory == inventory,
                  plan.source == destination, registrations[plan.paneID] == plan.registration else {
                throw TerminalInputError.stale
            }
        }
    }

    /// Select is not an input acknowledgement. A new visit starts closed until
    /// its output has been consumed; A -> B -> A never revives A's old focus.
    @discardableResult
    public func select(pane: Int) throws -> Destination {
        try select(pane: pane, renewingVisit: false)
    }

    func select(pane: Int, renewingVisit: Bool) throws -> Destination {
        let (selected, notification) = try lock.withLock { () -> (Destination, ((@Sendable (State) -> Void)?, State)?) in
            guard !retired, let registration = registrations[pane] else { throw TerminalInputError.unavailable }
            if renewingVisit, destination?.paneID != pane || destination?.registration != registration {
                throw TerminalInputError.stale
            }
            if !renewingVisit, let destination, destination.paneID == pane, destination.registration == registration {
                return (destination, nil)
            }
            let selected = Destination(paneID: pane, owner: owner, registration: registration, visit: UUID())
            destination = selected; ready = false; cancelPointersLocked()
            let notification = advance()
            guard !retired else { throw TerminalInputError.sequenceExhausted }
            return (selected, notification)
        }
        if let (handler, state) = notification { handler?(state) }
        return selected
    }

    /// A focus may be prepared before the first output arrives, but actual input
    /// admission remains closed. Capturing does not change selection or readiness.
    public func capture() throws -> Destination {
        try lock.withLock {
            guard !retired, let destination else { throw TerminalInputError.unavailable }
            return destination
        }
    }
    public func validateAdmission(_ selected: Destination) throws {
        guard permitsInput else { throw TerminalInputError.unavailable }
        try lock.withLock {
            guard !retired, ready, destination == selected,
                  registrations[selected.paneID] == selected.registration else { throw TerminalInputError.stale }
        }
    }
    /// Previously admitted input and cleanup stay deliverable to their original
    /// live registration, even while another pane is shown. No current-pane lookup.
    public func validateDelivery(_ selected: Destination) throws {
        guard permitsInput else { throw TerminalInputError.unavailable }
        try lock.withLock {
            guard !retired, selected.owner == owner,
                  registrations[selected.paneID] == selected.registration else { throw TerminalInputError.stale }
        }
    }

    /// Called only by the transport after its pump's model-consumption callback.
    /// Delayed output from a previous visit, closed pane or connection is inert.
    public func didApplyOutput(_ selected: Destination) {
        let notification = lock.withLock { () -> ((@Sendable (State) -> Void)?, State)? in
            guard !retired, !ready, destination == selected,
                  registrations[selected.paneID] == selected.registration else { return nil }
            ready = true
            return advance()
        }
        if let (handler, state) = notification { handler?(state) }
    }

    /// Synchronous and idempotent: old writers cannot survive native teardown.
    public func retire() {
        let notification = lock.withLock { () -> ((@Sendable (State) -> Void)?, State)? in
            guard !retired else { return nil }
            retired = true; ready = false; destination = nil; registrations.removeAll(); paneOrder.removeAll()
            pointers.removeAll(); heldPointer = nil; pointerWaker = nil
            let notification = advance()
            observer = nil
            return notification
        }
        if let (handler, state) = notification { handler?(state) }
    }
    private func advance() -> ((@Sendable (State) -> Void)?, State) {
        if revision == UInt64.max {
            retired = true; ready = false; destination = nil; registrations.removeAll(); paneOrder.removeAll()
            pointers.removeAll(); heldPointer = nil; pointerWaker = nil
        } else { revision += 1 }
        return (observer, snapshot())
    }
}
