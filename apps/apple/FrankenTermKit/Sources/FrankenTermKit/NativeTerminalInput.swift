#if canImport(UIKit)
import GameController
import UIKit
import UIKit.UIGestureRecognizerSubclass
import SwiftUI

@MainActor
private enum TerminalFeedback {
    private static let preference = "frankenterm.keyboard.haptics"
    private static let impact = UIImpactFeedbackGenerator(style: .soft)
    private static let selection = UISelectionFeedbackGenerator()

    static var enabled: Bool {
        get { UserDefaults.standard.object(forKey: preference) as? Bool ?? true }
        set { UserDefaults.standard.set(newValue, forKey: preference) }
    }
    static func key() {
        if enabled { impact.impactOccurred(intensity: 0.45) }
    }
    static func changed() {
        if enabled { selection.selectionChanged() }
    }
    static func copied() {
        if enabled { UINotificationFeedbackGenerator().notificationOccurred(.success) }
    }
}

@MainActor
private final class TerminalTextPosition: UITextPosition {
    let owner: UUID
    let offset: Int
    init(owner: UUID, offset: Int) { self.owner = owner; self.offset = offset }
}

@MainActor
private final class TerminalTextRange: UITextRange {
    let owner: UUID
    let value: NSRange
    init(owner: UUID, value: NSRange) { self.owner = owner; self.value = value }
    override var start: UITextPosition { TerminalTextPosition(owner: owner, offset: value.location) }
    override var end: UITextPosition { TerminalTextPosition(owner: owner, offset: value.location + value.length) }
    override var isEmpty: Bool { value.length == 0 }
}

@MainActor
private final class TerminalSelectionRect: UITextSelectionRect {
    let value: CGRect
    let first: Bool, last: Bool
    init(_ value: CGRect, first: Bool, last: Bool) { self.value = value; self.first = first; self.last = last }
    override var rect: CGRect { value }
    override var writingDirection: NSWritingDirection { .natural }
    override var containsStart: Bool { first }
    override var containsEnd: Bool { last }
    override var isVertical: Bool { false }
}

/// Geometry comes from the same source as the displayed terminal. An old frame
/// cannot move this responder's IME candidate window onto a different machine.
public struct NativeTerminalCaret {
    public let source: TerminalSource
    /// Monotonic caret projection snapshot, advanced whenever cursor or local
    /// viewport geometry changes. Repeating an identical snapshot is harmless.
    public let revision: UInt64
    public let rect: CGRect
    public init(source: TerminalSource, revision: UInt64, rect: CGRect) {
        self.source = source; self.revision = revision; self.rect = rect
    }
}

/// An actual UIKit text-input client, containing ONLY the bounded uncommitted
/// composition. The terminal renderer remains a sibling/parent surface. One
/// instance belongs to one immutable keyboard session and is never retargeted.
@MainActor
public final class NativeTerminalInputView: UIView, UITextInput {
    public let session: TerminalKeyboardSession
    public let isReadOnly: Bool
    public var onFailure: (@MainActor (Error) -> Void)?
    public var onPasteReview: (@MainActor (TerminalPasteReview) -> Void)?
    public var onRetired: (@MainActor () -> Void)?
    /// Only an intentional Hide Keyboard action asks for a fresh focus with
    /// the software keyboard hidden. OS resignation/deactivation never does.
    public var onKeyboardDismissed: (@MainActor () -> Void)?
    /// Keeps the keyboard up while a handoff moves its input to another terminal.
    public weak var keyboardHolder: TerminalKeyboardHolder?
    /// Asked when a key arrives while no caret is drawn: true while the live
    /// screen is still the one shown, only being redrawn (a resize or new
    /// text size), so typing still reaches it.
    public var onInputWithoutProjection: (@MainActor () -> Bool)?
    /// A pure check for the same live, foreground terminal awaiting a redraw.
    /// User paste may wait for its caret, but never for first attachment,
    /// history, another pane, or a replacement keyboard to become interactive.
    public var onPasteAwaitingProjection: (@MainActor () -> Bool)?
    /// Invoked ONLY when an explicit user-initiated `paste(_:)` read the
    /// pasteboard while `canRequestPaste` was true, and the responder retired
    /// mid-read because iOS presented the system "Allow Paste" permission alert
    /// (`.active -> .inactive`). The session owner may preserve ONLY this paste
    /// across transient deactivation under strict session-identity + timeout
    /// checks.
    public var onDeferredAllowPaste: (@MainActor (String) -> Void)?
    public private(set) var accessoryModifiers = TerminalAccessoryModifiers()
    public private(set) var pendingPaste: TerminalPasteReview?

    public weak var inputDelegate: (any UITextInputDelegate)?
    public lazy var tokenizer: any UITextInputTokenizer = UITextInputStringTokenizer(textInput: self)
    public var markedTextStyle: [NSAttributedString.Key: Any]?
    public var selectionAffinity: UITextStorageDirection = .forward
    public var textInputView: UIView { self }
    public var isEditable: Bool { acceptsKeys && hasGeometry }
    /// Keys need no caret: the key row stays usable while the live screen is
    /// redrawn, and its keys are admitted like typing (see `typed`).
    private var acceptsKeys: Bool { !isReadOnly && session.acceptsInput && !retiring && !ordinaryInputBlocked }
    /// Review keeps its exact focus alive while withholding ordinary typing.
    /// Only confirmPaste may use this separate admission while a panel covers
    /// the terminal; a new source/geometry still invalidates the candidate.
    public var canReviewPaste: Bool { !isReadOnly && session.acceptsPaste && hasGeometry && !retiring }
    /// A deliberate paste already owns this responder until its next live caret.
    public var isWaitingForPasteProjection: Bool { deferredPaste != nil }
    public var canRequestPaste: Bool {
        !isReadOnly && session.acceptsPaste && !retiring && !ordinaryInputBlocked && onPasteReview != nil
            && (hasGeometry || (geometryRevision > 0 && onPasteAwaitingProjection?() == true))
    }
    public var autocapitalizationType: UITextAutocapitalizationType = .none
    public var autocorrectionType: UITextAutocorrectionType = .no
    public var spellCheckingType: UITextSpellCheckingType = .no
    public var smartQuotesType: UITextSmartQuotesType = .no
    public var smartDashesType: UITextSmartDashesType = .no
    public var smartInsertDeleteType: UITextSmartInsertDeleteType = .no
    public var keyboardType: UIKeyboardType = .default
    public var keyboardAppearance: UIKeyboardAppearance = .default
    public var returnKeyType: UIReturnKeyType = .default
    public var enablesReturnKeyAutomatically = false
    public var isSecureTextEntry = false
    public var textContentType: UITextContentType! = nil
    public var writingToolsBehavior: UIWritingToolsBehavior = .none

    private let textStorage = NSTextStorage()
    private let layoutManager = NSLayoutManager()
    private let textContainer = NSTextContainer(size: .zero)
    private var caret = CGRect(x: 0, y: 0, width: 2, height: 20)
    private var geometryRevision: UInt64 = 0
    private var hasGeometry = false
    private var compositionOrigin = CGPoint.zero
    private var font = UIFont.monospacedSystemFont(ofSize: 15, weight: .regular)
    private var foreground = UIColor.label
    private var stateObservation: UUID?
    private var observedPhase: TerminalKeyboardPhase = .active
    private let hardwarePreferences: TerminalHardwarePreferencesStore
    private let pasteboard: UIPasteboard
    private let pasteProjectionWait: Duration
    private struct DeferredPaste {
        let review: TerminalPasteReview
        let expires: ContinuousClock.Instant
    }
    private var deferredPaste: DeferredPaste?
    private var pasteExpiry: Task<Void, Never>?
    private var physicalKeys: [UInt16: TerminalHardwareKey] = [:]
    /// A review or composition takes over input until a new physical press.
    /// Keep captured downs in physicalKeys for their matching release.
    private var interruptedKeys: Set<UInt16> = []
    /// Native-layout presses keep native ownership through repeats and release,
    /// even if settings change while an Option/dead key is still held. Only
    /// ordinary HID usages 1..<0xE0 enter this finite set.
    private var textSystemKeys: Set<UInt16> = []
    /// UIKit reports a hardware key once however long it is held, so the last
    /// terminal key pressed repeats here while it stays down, as on a desktop.
    /// A key-row arrow held down repeats the same way.
    private enum RepeatOwner: Equatable {
        case hardware(UInt16), row(UInt16), pad
    }
    private var repeatingKey: (owner: RepeatOwner, timer: Timer)?
    /// A repeated or interrupted touch must not turn into a tap on lift.
    private enum RowHold { case pending, repeated, interrupted }
    private var heldRowKeys: [UInt16: RowHold] = [:]
    /// The pause before a held key repeats, then the time between repeats.
    public var keyRepeat: (delay: TimeInterval, interval: TimeInterval) = (0.4, 0.1)
    private var retiring = false
    private var enteredWindow = false
    private var keyboardRequested = false
    private var reviewingPaste = false
    private var ordinaryInputBlocked: Bool { reviewingPaste || pendingPaste != nil || deferredPaste != nil }
    private var controlButton: UIButton?
    private var altButton: UIButton?
    private var shiftButton: UIButton?
    private var composeButton: UIButton?
    private var padButton: UIButton?
    private var shortcuts: UIScrollView?
    private var arrows: UIStackView?
    private var groups: [UIView] = []
    private var padDirection: TerminalArrow?
    private var padDrag: (modifiers: TerminalKeyModifiers, sentKey: Bool)?
    private struct AccessoryAppearance: Equatable {
        let enabled, canCompose, showingArrows: Bool
        let modifiers: TerminalAccessoryModifiers
        let theme: TerminalChromeTheme?
    }
    private var lastAccessoryAppearance: AccessoryAppearance?
    public var onComposeCommand: (@MainActor () -> Void)? {
        didSet { updateAccessory() }
    }
    private var terminalButtons: [UIButton] = []
    private var dismissButton: UIButton?
    private weak var accessoryBar: UIView?
    private var theme: TerminalChromeTheme?
    private lazy var accessory = makeAccessory()
    /// Copy (⌘C or the edit menu) of the terminal's own selection, which the
    /// owning view keeps; this responder's document holds only composition.
    public var canCopySelection: (@MainActor () -> Bool)?
    public var copySelection: (@MainActor () -> Void)?

    public init(session: TerminalKeyboardSession, readOnly: Bool = false,
                hardwarePreferences: TerminalHardwarePreferencesStore = .shared,
                pasteboard: UIPasteboard? = nil, pasteProjectionWait: Duration = .seconds(5)) throws {
        guard pasteProjectionWait > .zero, pasteProjectionWait <= .seconds(5) else {
            throw TerminalKeyboardError.invalidRange
        }
        self.session = session; isReadOnly = readOnly
        self.hardwarePreferences = hardwarePreferences
        self.pasteboard = pasteboard ?? .general; self.pasteProjectionWait = pasteProjectionWait
        super.init(frame: .zero)
        isOpaque = false; backgroundColor = .clear
        accessibilityLabel = "Terminal keyboard"
        accessibilityHint = "Types into the selected terminal."
        textContainer.lineFragmentPadding = 0
        layoutManager.addTextContainer(textContainer)
        textStorage.addLayoutManager(layoutManager)
        stateObservation = try session.observeState { [weak self] in self?.stateChanged() }
        NotificationCenter.default.addObserver(self, selector: #selector(sceneDeactivated(_:)),
                                               name: UIScene.willDeactivateNotification, object: nil)
        NotificationCenter.default.addObserver(self, selector: #selector(applicationDeactivated),
                                               name: UIApplication.willResignActiveNotification, object: nil)
        refreshComposition()
    }
    @available(*, unavailable)
    public required init?(coder: NSCoder) { fatalError("Use init(session:)") }
    deinit { NotificationCenter.default.removeObserver(self) }

    public override var canBecomeFirstResponder: Bool { !isReadOnly && session.acceptsInput && hasGeometry && !retiring }
    public override var inputAccessoryView: UIView? { accessory }
    // A remote shell may contain text even though our local composition is
    // empty. Keep the software Backspace enabled without mirroring that shell.
    public var hasText: Bool { !isReadOnly && session.acceptsInput && !ordinaryInputBlocked }

    /// Install before restoring first responder for a command's Review step.
    /// Pending paste candidates also impose this hold automatically. Releasing
    /// the panel's hold cannot revive a candidate cleared by source retirement.
    public func setReviewingPaste(_ reviewing: Bool) {
        reviewingPaste = reviewing
        if reviewing { cancelDeferredPaste(); accessoryModifiers.clear() }
        updateAccessory()
    }

    public func updateCaret(_ value: NativeTerminalCaret) throws {
        guard value.source == session.originalFocus.source, value.revision > 0,
              value.revision >= geometryRevision else { throw TerminalInputError.stale }
        let r = value.rect
        guard [r.minX, r.minY, r.width, r.height].allSatisfy({ $0.isFinite }),
              abs(r.minX) <= 1_000_000, abs(r.minY) <= 1_000_000,
              r.width > 0, r.width <= 4096, r.height > 0, r.height <= 4096 else {
            throw TerminalKeyboardError.invalidRange
        }
        guard value.revision > geometryRevision || (hasGeometry && r == caret) else { throw TerminalInputError.stale }
        let changed = !hasGeometry || caret != r
        if changed { inputDelegate?.selectionWillChange(self) }
        caret = r; geometryRevision = value.revision; hasGeometry = true
        updateAccessory(); setNeedsLayout(); setNeedsDisplay()
        if changed { inputDelegate?.selectionDidChange(self) }
        deliverDeferredPaste()
    }
    /// A resize, font change or viewport without the live cursor invalidates
    /// the displayed projection. Preserve uncommitted composition, but stop
    /// new input and hide candidate geometry until a matching frame completes.
    /// Key-up cleanup remains available for keys admitted before invalidation.
    /// Ctrl and alt the user set stay set: a new text size or a look at
    /// history does not change what the next key should send.
    public func invalidateRenderedCaret(source: TerminalSource) throws {
        guard source == session.originalFocus.source else { throw TerminalInputError.stale }
        if deferredPaste != nil, onPasteAwaitingProjection?() != true { cancelDeferredPaste() }
        guard hasGeometry else { return }
        inputDelegate?.selectionWillChange(self)
        hasGeometry = false; pendingPaste = nil
        updateAccessory(); setNeedsLayout(); setNeedsDisplay()
        inputDelegate?.selectionDidChange(self)
    }
    public func updateAppearance(font: UIFont, foreground: UIColor) {
        guard font.pointSize.isFinite, (6...128).contains(font.pointSize) else { return }
        self.font = font; self.foreground = foreground; refreshComposition()
    }
    public func requestKeyboard(_ visible: Bool) {
        keyboardRequested = visible
        if visible, window != nil, !isFirstResponder { _ = becomeFirstResponder() }
        else if !visible, isFirstResponder { hideKeyboard() }
    }
    public func hideKeyboard() {
        guard !retiring else { return }
        retire()
        onKeyboardDismissed?()
    }
    /// The caller runs the session's acknowledged handoff BEFORE installing a
    /// new responder. This operation is for OS interruption/disposal, and never
    /// commits unsubmitted composition or sends a synthetic Return.
    public func retire() {
        guard !retiring else { return }
        retiring = true
        keyboardRequested = false
        cancelDeferredPaste()
        inputDelegate?.textWillChange(self); inputDelegate?.selectionWillChange(self)
        accessoryModifiers.clear(); pendingPaste = nil; physicalKeys.removeAll(); textSystemKeys.removeAll(); stopRepeating()
        interruptedKeys.removeAll()
        session.suspend()
        if let token = stateObservation { session.removeStateObserver(token); stateObservation = nil }
        refreshComposition()
        inputDelegate?.selectionDidChange(self); inputDelegate?.textDidChange(self)
        // A handoff's next terminal takes the keyboard from the holder. Without
        // it the keyboard drops and rises between them, and both terminals are
        // resized for a keyboard that is gone for a moment.
        if !(session.handedOff && isFirstResponder && keyboardHolder?.hold(from: self, accessory: accessory) == true) {
            _ = super.resignFirstResponder()
        }
        onRetired?()
    }
    public override func resignFirstResponder() -> Bool {
        let resigned = super.resignFirstResponder()
        if resigned { retire() }
        return resigned
    }
    public override func didMoveToWindow() {
        super.didMoveToWindow()
        if window != nil {
            enteredWindow = true
            if keyboardRequested { _ = becomeFirstResponder() }
        }
        else if enteredWindow { retire() }
    }
    @objc private func sceneDeactivated(_ notification: Notification) {
        guard let scene = notification.object as? UIScene, scene === window?.windowScene else { return }
        retire()
    }
    @objc private func applicationDeactivated() { retire() }
    private func stateChanged() {
        let changed = observedPhase != session.phase
        observedPhase = session.phase
        if session.phase == .retired || session.phase == .suspending { retire(); return }
        if !session.acceptsPaste { cancelDeferredPaste() }
        refreshComposition()
        if changed, let failure = session.lastFailure { onFailure?(failure) }
    }

    private func makePosition(_ offset: Int) -> TerminalTextPosition {
        TerminalTextPosition(owner: session.id, offset: offset)
    }
    private func makeRange(_ value: NSRange) -> TerminalTextRange {
        TerminalTextRange(owner: session.id, value: value)
    }
    private func offset(_ position: UITextPosition) -> Int? {
        guard let p = position as? TerminalTextPosition, p.owner == session.id,
              TerminalMarkedText.valid(NSRange(location: p.offset, length: 0), in: session.document.text) else { return nil }
        return p.offset
    }
    private func value(_ range: UITextRange) -> NSRange? {
        guard let r = range as? TerminalTextRange, r.owner == session.id,
              TerminalMarkedText.valid(r.value, in: session.document.text) else { return nil }
        return r.value
    }
    public var beginningOfDocument: UITextPosition { makePosition(0) }
    public var endOfDocument: UITextPosition { makePosition(session.document.utf16Count) }
    public var selectedTextRange: UITextRange? {
        get { makeRange(session.document.selection) }
        set {
            guard let newValue, let selection = value(newValue) else { return }
            mutate { try session.select(selection) }
        }
    }
    public var markedTextRange: UITextRange? {
        session.document.isMarked ? makeRange(NSRange(location: 0, length: session.document.utf16Count)) : nil
    }
    /// UIKit-originated mutations must NOT recursively notify its input delegate.
    /// Delegate notifications are used for external lifecycle/selection changes.
    private func mutate(_ operation: () throws -> Void) {
        guard !retiring, hasGeometry, !ordinaryInputBlocked else { return }
        do { try operation(); refreshComposition() }
        catch { onFailure?(error) }
    }
    /// Typing while no rendered projection exists (for example while history
    /// is shown) is still not sent; the owner may bring the live screen back.
    /// While the live screen is only being redrawn, text, keys and an input
    /// method's composition are taken as usual: none needs caret geometry, and
    /// the candidate is drawn again at the next caret. UIKit's calls stay
    /// authoritative; a dropped commit would lose text it considers sent.
    private func typed(_ operation: () throws -> Void) {
        guard !ordinaryInputBlocked else { return }
        if !retiring, !hasGeometry {
            guard onInputWithoutProjection?() == true else { return }
            do { try operation(); refreshComposition() }
            catch { onFailure?(error) }
            return
        }
        mutate(operation)
    }
    public func text(in range: UITextRange) -> String? {
        guard let range = value(range) else { return nil }
        return try? session.document.substring(range)
    }
    public func replace(_ range: UITextRange, withText text: String) {
        guard let range = value(range) else { return }
        if !session.document.isMarked, range == NSRange(location: 0, length: 0) {
            insertText(text); return
        }
        typed { try session.replace(range, with: text) }
    }
    public func setMarkedText(_ markedText: String?, selectedRange: NSRange) {
        // Helper modifiers never silently transform a native language candidate.
        // Starting IME returns them to the visibly inactive state.
        typed {
            try session.setMarkedText(markedText, selectedRange: selectedRange)
            accessoryModifiers.clear()
        }
    }
    public func unmarkText() { typed { try session.unmarkText() } }
    public func insertText(_ text: String) {
        typed {
            let modifiers = accessoryModifiers.modifiers
            if modifiers == [.shift], text.utf8.count != 1 {
                // A native candidate or emoji has no single US key to shift.
                try session.insertText(text)
                if !text.isEmpty { accessoryModifiers.consume() }
            } else if !session.document.isMarked,
                      !modifiers.isEmpty || ["\n", "\r", "\t"].contains(text) {
                let key = try TerminalHardwareRouting.accessoryKey(text: text, modifiers: modifiers)
                try session.key(key, phase: .press); accessoryModifiers.consume()
            } else { try session.insertText(text) }
            if text.count == 1 { TerminalFeedback.key() }
        }
    }
    public func deleteBackward() {
        typed {
            if session.document.isMarked { try session.deleteBackward() }
            else {
                try session.key(TerminalHardwareKey(usage: 0x2A, modifiers: accessoryModifiers.modifiers), phase: .press)
                accessoryModifiers.consume()
            }
            TerminalFeedback.key()
        }
    }
    public func textRange(from: UITextPosition, to: UITextPosition) -> UITextRange? {
        guard let start = offset(from), let end = offset(to) else { return nil }
        return makeRange(NSRange(location: min(start, end), length: abs(end - start)))
    }
    public func position(from: UITextPosition, offset delta: Int) -> UITextPosition? {
        guard let base = offset(from) else { return nil }
        let (next, overflow) = base.addingReportingOverflow(delta)
        guard !overflow, TerminalMarkedText.valid(NSRange(location: next, length: 0), in: session.document.text) else { return nil }
        return makePosition(next)
    }
    public func position(from: UITextPosition, in direction: UITextLayoutDirection, offset distance: Int) -> UITextPosition? {
        guard let base = offset(from), distance != Int.min else { return nil }
        switch direction {
        case .left: return position(from: from, offset: -distance)
        case .right: return position(from: from, offset: distance)
        case .up, .down:
            let rect = caretRect(for: makePosition(base))
            let delta = CGFloat(distance) * max(font.lineHeight, 1) * (direction == .up ? -1 : 1)
            guard delta.isFinite else { return nil }
            return closestPosition(to: CGPoint(x: rect.minX, y: rect.midY + delta))
        @unknown default: return nil
        }
    }
    public func compare(_ position: UITextPosition, to other: UITextPosition) -> ComparisonResult {
        guard let a = offset(position), let b = offset(other) else { return .orderedSame }
        return a == b ? .orderedSame : (a < b ? .orderedAscending : .orderedDescending)
    }
    public func offset(from: UITextPosition, to: UITextPosition) -> Int {
        guard let a = offset(from), let b = offset(to) else { return 0 }
        return b - a
    }
    public func position(within range: UITextRange, farthestIn direction: UITextLayoutDirection) -> UITextPosition? {
        guard let r = value(range) else { return nil }
        switch direction {
        case .left, .up: return makePosition(r.location)
        case .right, .down: return makePosition(r.location + r.length)
        @unknown default: return nil
        }
    }
    public func characterRange(byExtending position: UITextPosition, in direction: UITextLayoutDirection) -> UITextRange? {
        guard let index = offset(position) else { return nil }
        let text = session.document.text as NSString
        let backward = direction == .left || direction == .up
        guard backward ? index > 0 : index < text.length else { return nil }
        return makeRange(text.rangeOfComposedCharacterSequence(at: backward ? index - 1 : index))
    }
    public func baseWritingDirection(for position: UITextPosition, in direction: UITextStorageDirection) -> NSWritingDirection { .natural }
    public func setBaseWritingDirection(_ writingDirection: NSWritingDirection, for range: UITextRange) {
        // There is no terminal-side writing-direction command here. TextKit
        // derives the marked candidate's Unicode direction from its text.
    }

    private func refreshComposition() {
        let text = session.document.text
        textStorage.setAttributedString(NSAttributedString(string: text, attributes: [
            .font: font, .foregroundColor: foreground,
            .underlineStyle: NSUnderlineStyle.single.rawValue
        ]))
        if session.document.selection.length > 0 {
            textStorage.addAttribute(.backgroundColor, value: UIColor.systemBlue.withAlphaComponent(0.25),
                                     range: session.document.selection)
        }
        updateAccessory(); setNeedsLayout(); setNeedsDisplay()
    }
    public override func layoutSubviews() {
        super.layoutSubviews()
        let x = max(0, min(caret.minX, max(0, bounds.width - 44)))
        compositionOrigin = CGPoint(x: x, y: max(0, min(caret.minY, max(0, bounds.height - font.lineHeight))))
        textContainer.size = CGSize(width: max(44, bounds.width - x), height: .greatestFiniteMagnitude)
    }
    public override func draw(_ rect: CGRect) {
        guard hasGeometry, session.document.isMarked, !session.document.text.isEmpty else { return }
        layoutIfNeeded()
        let visible = rect.offsetBy(dx: -compositionOrigin.x, dy: -compositionOrigin.y)
        let glyphs = layoutManager.glyphRange(forBoundingRect: visible, in: textContainer)
        layoutManager.drawBackground(forGlyphRange: glyphs, at: compositionOrigin)
        layoutManager.drawGlyphs(forGlyphRange: glyphs, at: compositionOrigin)
    }
    public func caretRect(for position: UITextPosition) -> CGRect {
        guard let index = offset(position), hasGeometry else { return .zero }
        guard !session.document.text.isEmpty else { return caret }
        layoutIfNeeded(); layoutManager.ensureLayout(for: textContainer)
        let count = session.document.utf16Count
        let probe = min(index, count - 1)
        let glyph = layoutManager.glyphIndexForCharacter(at: probe)
        let fragment = layoutManager.lineFragmentRect(forGlyphAt: glyph, effectiveRange: nil)
        let slots = layoutManager.getLineFragmentInsertionPoints(forCharacterAt: probe,
            alternatePositions: false, inDisplayOrder: false, positions: nil, characterIndexes: nil)
        // Every insertion point belongs to this bounded composition document.
        guard slots > 0, slots <= count + 1 else { return caret }
        var positions = [CGFloat](repeating: 0, count: slots)
        var indexes = [Int](repeating: 0, count: slots)
        let actual = layoutManager.getLineFragmentInsertionPoints(forCharacterAt: probe,
            alternatePositions: false, inDisplayOrder: false, positions: &positions, characterIndexes: &indexes)
        if actual == slots, let match = indexes.firstIndex(of: index) {
            return CGRect(x: compositionOrigin.x + fragment.minX + positions[match],
                          y: compositionOrigin.y + fragment.minY, width: max(1, caret.width), height: fragment.height)
        }
        // A trailing hard line break has an empty final line fragment.
        if index == count, layoutManager.extraLineFragmentTextContainer === textContainer {
            let extra = layoutManager.extraLineFragmentRect
            return CGRect(x: compositionOrigin.x + extra.minX, y: compositionOrigin.y + extra.minY,
                          width: max(1, caret.width), height: max(font.lineHeight, extra.height))
        }
        return caret
    }
    private func rectangles(_ range: NSRange) -> [CGRect] {
        guard hasGeometry else { return [] }
        if range.length == 0 { return [caretRect(for: makePosition(range.location))] }
        layoutIfNeeded(); layoutManager.ensureLayout(for: textContainer)
        let glyphs = layoutManager.glyphRange(forCharacterRange: range, actualCharacterRange: nil)
        var result: [CGRect] = []
        layoutManager.enumerateEnclosingRects(forGlyphRange: glyphs,
            withinSelectedGlyphRange: NSRange(location: NSNotFound, length: 0), in: textContainer) { rect, stop in
                if result.count >= 512 { stop.pointee = true; return }
                result.append(rect.offsetBy(dx: self.compositionOrigin.x, dy: self.compositionOrigin.y))
            }
        return result
    }
    public func firstRect(for range: UITextRange) -> CGRect {
        guard let r = value(range) else { return .zero }
        return rectangles(r).first ?? .zero
    }
    public func selectionRects(for range: UITextRange) -> [UITextSelectionRect] {
        guard let r = value(range) else { return [] }
        let rects = rectangles(r)
        return rects.enumerated().map { TerminalSelectionRect($0.element, first: $0.offset == 0, last: $0.offset == rects.count - 1) }
    }
    public func closestPosition(to point: CGPoint) -> UITextPosition? {
        guard hasGeometry, point.x.isFinite, point.y.isFinite else { return nil }
        guard !session.document.text.isEmpty else { return makePosition(0) }
        layoutIfNeeded(); layoutManager.ensureLayout(for: textContainer)
        let local = CGPoint(x: point.x - compositionOrigin.x, y: point.y - compositionOrigin.y)
        var fraction: CGFloat = 0
        let index = min(layoutManager.characterIndex(for: local, in: textContainer,
                                                     fractionOfDistanceBetweenInsertionPoints: &fraction), session.document.utf16Count)
        if index == session.document.utf16Count { return makePosition(index) }
        let cluster = (session.document.text as NSString).rangeOfComposedCharacterSequence(at: index)
        return makePosition(fraction > 0.5 ? cluster.location + cluster.length : cluster.location)
    }
    public func closestPosition(to point: CGPoint, within range: UITextRange) -> UITextPosition? {
        guard let r = value(range), let closest = closestPosition(to: point), let p = offset(closest) else { return nil }
        return makePosition(max(r.location, min(p, r.location + r.length)))
    }
    public func characterRange(at point: CGPoint) -> UITextRange? {
        guard let p = closestPosition(to: point), let index = offset(p) else { return nil }
        if index == session.document.utf16Count { return makeRange(NSRange(location: index, length: 0)) }
        return makeRange((session.document.text as NSString).rangeOfComposedCharacterSequence(at: index))
    }

    private func modifiers(_ flags: UIKeyModifierFlags) -> TerminalKeyModifiers {
        var value: TerminalKeyModifiers = []
        if flags.contains(.shift) { value.insert(.shift) }
        if flags.contains(.control) { value.insert(.control) }
        if flags.contains(.alternate) { value.insert(.alt) }
        if flags.contains(.command) { value.insert(.command) }
        if flags.contains(.alphaShift) { value.insert(.capsLock) }
        return value
    }
    public override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        var unhandled = Set<UIPress>()
        for press in presses {
            guard let key = press.key, let usage = UInt16(exactly: key.keyCode.rawValue) else {
                unhandled.insert(press)
                continue
            }
            // UIKit may report another down for a held key even after its timer
            // stopped. It must neither type nor cancel a new key's repeat.
            if interruptedKeys.contains(usage) { continue }
            // Pressing another key ends a repeat, as on a desktop; a modifier does not.
            if !(0xE0...0xE7).contains(usage) { stopRepeating() }
            let mods = modifiers(key.modifierFlags)
            if textSystemKeys.contains(usage) {
                unhandled.insert(press); continue
            }
            let preferences = hardwarePreferences.current
            // Already admitted keys keep their mapping. The default classifier
            // still reserves IME and physical Command/Control-Space for UIKit.
            let routingPreferences = physicalKeys[usage] == nil ? preferences : .init()
            guard TerminalHardwareRouting.destination(usage: usage, modifiers: mods,
                                                       hasMarkedText: session.document.isMarked,
                                                       preferences: routingPreferences) == .terminal else {
                if usage > 0, usage < 0xE0, physicalKeys[usage] == nil { textSystemKeys.insert(usage) }
                unhandled.insert(press); continue
            }
            beginTerminalPress(key, usage: usage, modifiers: mods, preferences: preferences)
        }
        if !unhandled.isEmpty { super.pressesBegan(unhandled, with: event) }
    }
    private func beginTerminalPress(_ key: UIKey, usage: UInt16, modifiers: TerminalKeyModifiers,
                                    preferences: TerminalHardwarePreferences) {
        if ordinaryInputBlocked {
            interruptedKeys.insert(usage)
            return
        }
        typed {
            if let held = physicalKeys[usage] {
                // UIKit supplies its own repeat for this key.
                try session.key(held, phase: .repeated)
                return
            }
            guard physicalKeys.count < 32 else { throw TerminalKeyboardError.capacity }
            let value = try TerminalHardwareRouting.key(
                usage: usage, modifiers: modifiers, characters: key.charactersIgnoringModifiers,
                preferences: preferences, accessoryModifiers: accessoryModifiers.modifiers)
            try session.key(value, phase: .down)
            physicalKeys[usage] = value
            accessoryModifiers.consume()
            startRepeating(.hardware(usage)) { $0.repeatHeldKey(usage) }
        }
    }
    private func startRepeating(_ owner: RepeatOwner, _ tick: @escaping @MainActor (NativeTerminalInputView) -> Void) {
        stopRepeating()
        let timer = Timer(fire: Date(timeIntervalSinceNow: keyRepeat.delay), interval: keyRepeat.interval,
                          repeats: true) { [weak self] timer in
            guard let self else { timer.invalidate(); return }
            MainActor.assumeIsolated { tick(self) }
        }
        // Common modes: a held key keeps repeating while a scroll is tracked.
        RunLoop.main.add(timer, forMode: .common)
        repeatingKey = (owner, timer)
    }
    private func stopRepeating(_ owner: RepeatOwner? = nil) {
        guard let repeating = repeatingKey, owner == nil || owner == repeating.owner else { return }
        repeating.timer.invalidate(); repeatingKey = nil
    }
    private func repeatHeldKey(_ usage: UInt16) {
        guard let key = physicalKeys[usage] else { stopRepeating(.hardware(usage)); return }
        // A repeat waits until the keys before it are taken, so a slow
        // connection never fills the bounded queue with repeats.
        guard session.accounting.pendingEvents == 0 else { return }
        typed { try session.key(key, phase: .repeated) }
    }
    private var rowEnabled: Bool { acceptsKeys && !session.document.isMarked }
    @discardableResult
    private func sendRowKey(_ usage: UInt16, modifiers: TerminalKeyModifiers, consume: Bool = true) -> Bool {
        guard rowEnabled else { return false }
        var admitted = false
        typed {
            try session.key(TerminalHardwareKey(usage: usage, modifiers: modifiers), phase: .press)
            if consume { accessoryModifiers.consume() }
            admitted = true
            TerminalFeedback.key()
        }
        return admitted
    }
    /// A held arrow repeats with the modifiers set when it was touched.
    private func holdRowKey(_ usage: UInt16) {
        guard rowEnabled, arrows?.isHidden == false else { return }
        let modifiers = accessoryModifiers.modifiers
        heldRowKeys[usage] = .pending
        startRepeating(.row(usage)) { view in
            guard let hold = view.heldRowKeys[usage], hold != .interrupted,
                  view.session.accounting.pendingEvents == 0 else { return }
            if view.sendRowKey(usage, modifiers: modifiers, consume: hold == .pending),
               view.heldRowKeys[usage] == .pending {
                view.heldRowKeys[usage] = .repeated
            }
        }
    }
    /// A direct accessibility activation may have no preceding touch-down.
    private func endRowHold(_ usage: UInt16) -> Bool {
        stopRepeating(.row(usage))
        switch heldRowKeys.removeValue(forKey: usage) {
        case .repeated, .interrupted: return true
        case .pending, nil: return false
        }
    }

    private func cancelArrows() {
        for usage in heldRowKeys.keys {
            stopRepeating(.row(usage))
            heldRowKeys[usage] = .interrupted
        }
        endPadDrag()
    }

    func endPadDrag() {
        padDrag = nil
        if padDirection != nil {
            stopRepeating(.pad)
            padDirection = nil
            padButton?.configuration?.image = Self.padImage
        }
    }

    @objc private func panPad(_ gesture: UIPanGestureRecognizer) {
        switch gesture.state {
        case .began, .changed:
            let delta = gesture.translation(in: gesture.view)
            movePad(by: delta, starting: gesture.state == .began)
        default: endPadDrag()
        }
    }

    func movePad(by delta: CGPoint, starting: Bool) {
        guard rowEnabled else { endPadDrag(); return }
        if starting {
            endPadDrag()
            padDrag = (accessoryModifiers.modifiers, false)
        }
        guard let drag = padDrag else { return }
        let next = TerminalArrow.direction(for: delta, holding: padDirection)
        guard next != padDirection else { return }
        stopRepeating(.pad)
        padDirection = next
        padButton?.configuration?.image = next.flatMap { UIImage(systemName: "arrow.\($0.name).circle.fill") } ?? Self.padImage
        guard let next else { return }
        let usage = next.rawValue
        guard sendRowKey(usage, modifiers: drag.modifiers, consume: !drag.sentKey),
              padDirection == next else { endPadDrag(); return }
        padDrag?.sentKey = true
        startRepeating(.pad) { view in
            guard view.padDirection == next, view.session.accounting.pendingEvents == 0 else { return }
            if !view.sendRowKey(usage, modifiers: drag.modifiers, consume: false) { view.endPadDrag() }
        }
    }
    private func finishPresses(_ presses: Set<UIPress>) -> Set<UIPress> {
        var unhandled = Set<UIPress>()
        for press in presses {
            guard let key = press.key, let usage = UInt16(exactly: key.keyCode.rawValue) else { unhandled.insert(press); continue }
            // A down swallowed during review has no matching release for
            // either the terminal or UIKit, even if the input mode changed.
            if interruptedKeys.remove(usage) != nil, physicalKeys[usage] == nil { continue }
            stopRepeating(.hardware(usage))
            if let captured = physicalKeys[usage] {
                do {
                    try session.key(captured, phase: .up)
                    physicalKeys[usage] = nil
                } catch {
                    // A rejected key-up cannot leave the captured key held in
                    // an otherwise active responder. Suspension owns bounded,
                    // source-bound releaseAll cleanup and stops new admission.
                    onFailure?(error); retire()
                }
            } else if textSystemKeys.remove(usage) != nil
                        || TerminalHardwareRouting.destination(usage: usage, modifiers: modifiers(key.modifierFlags),
                                                           hasMarkedText: session.document.isMarked,
                                                           preferences: hardwarePreferences.current) == .textSystem {
                unhandled.insert(press)
            }
        }
        return unhandled
    }
    public override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        let unhandled = finishPresses(presses)
        if !unhandled.isEmpty { super.pressesEnded(unhandled, with: event) }
    }
    public override func pressesCancelled(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        let unhandled = finishPresses(presses)
        if !unhandled.isEmpty { super.pressesCancelled(unhandled, with: event) }
    }

    public override func canPerformAction(_ action: Selector, withSender sender: Any?) -> Bool {
        if action == #selector(paste(_:)) {
            return canRequestPaste && pasteboard.hasStrings
        }
        // Terminal transcript selection/copy belongs to the semantic renderer,
        // not this deliberately empty local text document.
        if action == #selector(copy(_:)) { return canCopySelection?() == true }
        return false
    }
    public override func copy(_ sender: Any?) { copySelection?() }
    public override func paste(_ sender: Any?) {
        guard canRequestPaste, pasteboard.hasStrings else { return }
        // Capture before reading the pasteboard: iOS's "Allow Paste" permission
        // alert may briefly deactivate the scene and retire this responder while
        // `pasteboard.strings` is awaiting user approval.
        let deferredAllowPaste = onDeferredAllowPaste
        // Read only on the user's action. Never send a subset of a mixed
        // pasteboard or combine items from different clipboard revisions.
        let revision = pasteboard.changeCount
        let count = pasteboard.numberOfItems
        guard count <= TerminalPasteReview.maximumItems else {
            onFailure?(TerminalInputError.capacity)
            return
        }
        guard let items = pasteboard.strings, items.count == count, pasteboard.changeCount == revision else {
            onFailure?(TerminalClipboardError.unavailable)
            return
        }
        do {
            let text = try TerminalPasteReview.joinedText(items)
            if canRequestPaste {
                requestPaste(text: text)
            } else if let deferredAllowPaste {
                deferredAllowPaste(text)
            } else {
                requestPaste(text: text)
            }
        }
        catch { onFailure?(error) }
    }
    /// A deliberate user paste owns at most one bounded value while its live
    /// screen is redrawn. Capture text once, keep later keys behind it, and
    /// leave review/encoding to this exact keyboard after its caret returns.
    public func requestPaste(text: String) {
        guard !ordinaryInputBlocked else { return }
        guard canRequestPaste else { onFailure?(TerminalKeyboardError.unavailable); return }
        do {
            let review = try TerminalPasteReview(text: text, keyboardID: session.id, focus: session.originalFocus)
            if hasGeometry { offerPaste(review); return }
            let id = review.id, wait = pasteProjectionWait
            deferredPaste = DeferredPaste(review: review, expires: ContinuousClock.now.advanced(by: wait))
            updateAccessory()
            pasteExpiry = Task { [weak self] in
                do { try await Task.sleep(for: wait) } catch { return }
                guard let self, self.deferredPaste?.review.id == id else { return }
                self.cancelDeferredPaste()
                self.onFailure?(TerminalKeyboardError.unavailable)
            }
        } catch { onFailure?(error) }
    }
    /// No timer reads the clipboard or sends text. Only a newly admitted caret
    /// can finish the explicit request, still under its original focus owner.
    private func deliverDeferredPaste() {
        guard let waiting = deferredPaste else { return }
        guard ContinuousClock.now < waiting.expires else {
            cancelDeferredPaste(); onFailure?(TerminalKeyboardError.unavailable); return
        }
        guard canReviewPaste, !reviewingPaste, pendingPaste == nil,
              waiting.review.keyboardID == session.id, waiting.review.focus == session.originalFocus,
              onPasteAwaitingProjection?() == true, onPasteReview != nil else {
            cancelDeferredPaste(); return
        }
        cancelDeferredPaste()
        offerPaste(waiting.review)
    }
    func cancelDeferredPaste() {
        deferredPaste = nil; pasteExpiry?.cancel(); pasteExpiry = nil
        updateAccessory()
    }
    private func offerPaste(_ review: TerminalPasteReview) {
        pendingPaste = review; updateAccessory(); onPasteReview?(review)
    }
    public func requestPasteReview(text: String) {
        guard canReviewPaste, onPasteReview != nil, pendingPaste == nil, deferredPaste == nil else { return }
        do {
            let review = try TerminalPasteReview(text: text, keyboardID: session.id, focus: session.originalFocus)
            offerPaste(review)
        } catch { onFailure?(error) }
    }
    public func confirmPaste(id: UUID) throws {
        guard !retiring, hasGeometry, let review = pendingPaste, review.id == id,
              review.keyboardID == session.id, review.focus == session.originalFocus else { throw TerminalInputError.stale }
        try session.paste(review); pendingPaste = nil; updateAccessory()
    }
    public func cancelPaste(id: UUID) {
        if pendingPaste?.id == id { pendingPaste = nil; updateAccessory() }
    }

    private func key(_ label: String, symbol: String? = nil, action: (@MainActor () -> Void)? = nil) -> UIButton {
        let button = UIButton(type: .system)
        var config = UIButton.Configuration.filled()
        config.image = symbol.flatMap { UIImage(systemName: $0) }
        if config.image == nil { config.title = label }
        config.preferredSymbolConfigurationForImage = UIImage.SymbolConfiguration(pointSize: 18, weight: .medium)
        config.contentInsets = .zero
        config.cornerStyle = .capsule
        button.configuration = config
        button.accessibilityLabel = label
        button.accessibilityIdentifier = "terminal.key.\(label)"
        if let action { button.addAction(UIAction { _ in action() }, for: .touchUpInside) }
        button.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        return button
    }

    private func commandMenu() -> UIMenu {
        let chords = [("Interrupt  ⌃C", "c"), ("End of file  ⌃D", "d"), ("Clear screen  ⌃L", "l")]
        let actions = chords.map { title, character in
            UIAction(title: title) { [weak self] _ in
                guard let self, self.rowEnabled else { return }
                self.typed {
                    let chord = try TerminalHardwareRouting.accessoryKey(text: character, modifiers: [.control])
                    try self.session.key(chord, phase: .press)
                    TerminalFeedback.key()
                }
            }
        }
        let navigation = [("Home", UInt16(0x4A)), ("End", 0x4D), ("Page Up", 0x4B), ("Page Down", 0x4E)]
        let movement = navigation.map { title, usage in
            UIAction(title: title) { [weak self] _ in
                guard let self else { return }
                self.sendRowKey(usage, modifiers: self.accessoryModifiers.modifiers)
            }
        }
        let feedback = UIDeferredMenuElement.uncached { completion in
            completion([UIAction(title: "Haptic Feedback", state: TerminalFeedback.enabled ? .on : .off) { _ in
                TerminalFeedback.enabled.toggle()
                TerminalFeedback.changed()
            }])
        }
        return UIMenu(children: [UIMenu(options: .displayInline, children: actions),
                                 UIMenu(options: .displayInline, children: movement), feedback])
    }

    private func modifier(_ label: String, symbol: String,
                          cycle: @escaping (inout TerminalAccessoryModifiers) -> Void) -> UIButton {
        let button = key(label, symbol: symbol) { [weak self] in
            guard let self, self.rowEnabled else { return }
            cycle(&self.accessoryModifiers)
            TerminalFeedback.changed()
            self.updateAccessory()
        }
        button.accessibilityHint = "Tap once for the next key, twice to lock, again to turn off."
        return button
    }

    private func shortcutRow() -> UIScrollView {
        let escape = key("Escape", symbol: "escape") { [weak self] in
            guard let self else { return }
            self.sendRowKey(0x29, modifiers: self.accessoryModifiers.modifiers)
        }
        let tab = key("Tab", symbol: "arrow.right.to.line") { [weak self] in
            guard let self else { return }
            self.sendRowKey(0x2B, modifiers: self.accessoryModifiers.modifiers)
        }
        let control = modifier("Control modifier", symbol: "control") { $0.cycleControl() }
        let alt = modifier("Alt modifier", symbol: "option") { $0.cycleAlt() }
        let shift = modifier("Shift modifier", symbol: "shift") { $0.cycleShift() }
        controlButton = control
        altButton = alt
        shiftButton = shift
        let symbols = ["~", "|", "/", "-"].map { character in
            key(character) { [weak self] in self?.insertText(character) }
        }
        terminalButtons += [escape, tab] + symbols
        let row = UIStackView(arrangedSubviews: [escape, control, alt, shift, tab] + symbols)
        row.distribution = .fillEqually
        row.translatesAutoresizingMaskIntoConstraints = false
        let scroll = UIScrollView()
        scroll.showsHorizontalScrollIndicator = false
        scroll.addSubview(row)
        let content = scroll.contentLayoutGuide
        let frame = scroll.frameLayoutGuide
        NSLayoutConstraint.activate([
            row.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            row.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            row.topAnchor.constraint(equalTo: content.topAnchor),
            row.bottomAnchor.constraint(equalTo: content.bottomAnchor),
            row.heightAnchor.constraint(equalTo: frame.heightAnchor),
            row.widthAnchor.constraint(greaterThanOrEqualTo: frame.widthAnchor),
            escape.widthAnchor.constraint(greaterThanOrEqualToConstant: 38)
        ])
        return scroll
    }

    private func arrowRow() -> UIStackView {
        let row = UIStackView()
        row.distribution = .fillEqually
        for direction in TerminalArrow.allCases {
            let usage = direction.rawValue
            let button = key("\(direction.name.capitalized) arrow", symbol: "arrow.\(direction.name)") { [weak self] in
                guard let self, !self.endRowHold(usage), self.arrows?.isHidden == false else { return }
                self.sendRowKey(usage, modifiers: self.accessoryModifiers.modifiers)
            }
            button.addAction(UIAction { [weak self] _ in self?.holdRowKey(usage) }, for: .touchDown)
            button.addAction(UIAction { [weak self] _ in _ = self?.endRowHold(usage) }, for: [.touchUpOutside, .touchCancel])
            row.addArrangedSubview(button)
            terminalButtons.append(button)
        }
        row.isHidden = true
        return row
    }

    /// Keep the four directions legible at thumb size even before the first drag.
    private static let padImage: UIImage = {
        let renderer = UIGraphicsImageRenderer(size: CGSize(width: 24, height: 24))
        return renderer.image { context in
            let path = context.cgContext
            path.translateBy(x: 12, y: 12)
            path.setLineWidth(1.5)
            path.strokeEllipse(in: CGRect(x: -11, y: -11, width: 22, height: 22))
            path.fillEllipse(in: CGRect(x: -4, y: -4, width: 8, height: 8))
            for _ in 0..<4 {
                path.move(to: CGPoint(x: 0, y: -9.5))
                path.addLine(to: CGPoint(x: 2.5, y: -6))
                path.addLine(to: CGPoint(x: -2.5, y: -6))
                path.fillPath()
                path.rotate(by: .pi / 2)
            }
        }.withRenderingMode(.alwaysTemplate)
    }()

    private func makePad() -> UIButton {
        let pad = key("Arrow pad") { [weak self] in
            guard let self, self.rowEnabled, let arrows = self.arrows else { return }
            self.cancelArrows()
            arrows.isHidden.toggle()
            self.shortcuts?.isHidden = !arrows.isHidden
            TerminalFeedback.changed()
            self.updateAccessory()
        }
        pad.configuration?.title = nil
        pad.configuration?.image = Self.padImage
        pad.accessibilityHint = "Tap to switch between arrows and shortcuts, or drag in a direction and hold to repeat."
        let pan = UIPanGestureRecognizer(target: self, action: #selector(panPad(_:)))
        pan.maximumNumberOfTouches = 1
        pan.cancelsTouchesInView = true
        pad.addGestureRecognizer(pan)
        return pad
    }

    /// Only the middle group scrolls. Switching it to arrows keeps the
    /// keyboard, cursor and terminal viewport in place.
    private func makeAccessory() -> UIInputView {
        let view = UIInputView(frame: CGRect(x: 0, y: 0, width: 390, height: 50), inputViewStyle: .default)
        view.autoresizingMask = [.flexibleWidth]
        accessoryBar = view
        let command = key("Terminal commands", symbol: "command")
        command.menu = commandMenu()
        command.showsMenuAsPrimaryAction = true
        let compose = key("Compose command", symbol: "square.and.pencil") { [weak self] in
            guard let self, self.rowEnabled, let compose = self.onComposeCommand else { return }
            TerminalFeedback.changed()
            compose()
        }
        composeButton = compose
        let dismiss = key("Hide keyboard", symbol: "keyboard.chevron.compact.down") { [weak self] in
            TerminalFeedback.changed()
            self?.hideKeyboard()
        }
        dismiss.accessibilityIdentifier = "terminal.keyboard.hide"
        dismissButton = dismiss
        let pad = makePad()
        padButton = pad
        terminalButtons += [command, pad]
        let leading = UIStackView(arrangedSubviews: [command, compose])
        let trailing = UIStackView(arrangedSubviews: [pad, dismiss])
        let scroll = shortcutRow()
        let directions = arrowRow()
        arrows = directions
        shortcuts = scroll
        groups = [leading, scroll, directions, trailing]
        for group in groups {
            group.translatesAutoresizingMaskIntoConstraints = false
            group.layer.cornerRadius = 22
            group.layer.borderWidth = 0.5
            group.clipsToBounds = true
            group.semanticContentAttribute = .forceLeftToRight
            view.addSubview(group)
            group.heightAnchor.constraint(equalToConstant: 44).isActive = true
            group.centerYAnchor.constraint(equalTo: view.centerYAnchor).isActive = true
        }
        leading.distribution = .fillEqually
        trailing.distribution = .fillEqually
        let safe = view.safeAreaLayoutGuide
        NSLayoutConstraint.activate([
            leading.leadingAnchor.constraint(equalTo: safe.leadingAnchor, constant: 5),
            leading.widthAnchor.constraint(equalToConstant: 80),
            trailing.trailingAnchor.constraint(equalTo: safe.trailingAnchor, constant: -5),
            trailing.widthAnchor.constraint(equalToConstant: 84),
            scroll.leadingAnchor.constraint(equalTo: leading.trailingAnchor, constant: 6),
            scroll.trailingAnchor.constraint(equalTo: trailing.leadingAnchor, constant: -6),
            directions.leadingAnchor.constraint(equalTo: scroll.leadingAnchor),
            directions.trailingAnchor.constraint(equalTo: scroll.trailingAnchor)
        ])
        updateAccessory()
        return view
    }

    /// Colors the key row from the terminal's theme; the row keeps the
    /// system's colors until the first frame names one.
    public func applyTheme(_ theme: TerminalChromeTheme) {
        guard self.theme != theme else { return }
        self.theme = theme
        updateAccessory()
    }

    private func updateAccessory() {
        let enabled = rowEnabled
        if !enabled {
            stopRepeating()
            interruptedKeys.formUnion(physicalKeys.keys)
            cancelArrows()
        }
        guard accessoryBar != nil else { return }
        // A new caret arrives on nearly every rendered frame. Don't rebuild
        // button configurations or interrupt a held key on a redraw.
        let showingArrows = arrows?.isHidden == false
        let appearance = AccessoryAppearance(enabled: enabled, canCompose: onComposeCommand != nil,
                                             showingArrows: showingArrows, modifiers: accessoryModifiers, theme: theme)
        guard appearance != lastAccessoryAppearance else { return }
        lastAccessoryAppearance = appearance
        accessoryBar?.backgroundColor = theme.map { $0.tint(0.06) } ?? .secondarySystemBackground
        let cap = theme.map { $0.tint(0.2) } ?? .secondarySystemFill
        let text = theme?.foreground ?? .label
        for group in groups {
            group.backgroundColor = cap
            group.layer.borderColor = text.withAlphaComponent(0.16).cgColor
        }
        let accent = theme?.accent ?? .tintColor
        func style(_ button: UIButton?, active: Bool = false) {
            button?.configuration?.baseBackgroundColor = active ? accent : .clear
            button?.configuration?.baseForegroundColor = active ? TerminalChromeTheme.label(on: accent) : text
        }
        for button in terminalButtons { button.isEnabled = enabled; style(button) }
        composeButton?.isEnabled = enabled && onComposeCommand != nil
        style(composeButton)
        style(dismissButton)
        padButton?.accessibilityValue = showingArrows ? "Arrows" : "Shortcuts"
        style(padButton, active: showingArrows)
        func update(_ button: UIButton?, _ state: TerminalAccessoryModifiers.State, symbol: String) {
            button?.isEnabled = enabled
            button?.isSelected = state != .off
            button?.accessibilityValue = switch state { case .off: "Off"; case .oneShot: "Next key"; case .locked: "Locked" }
            style(button, active: state != .off)
            // A locked modifier stays on until tapped again; show the lock.
            button?.configuration?.image = UIImage(systemName: state == .locked ? "lock.fill" : symbol)
        }
        update(controlButton, accessoryModifiers.control, symbol: "control")
        update(altButton, accessoryModifiers.alt, symbol: "option")
        update(shiftButton, accessoryModifiers.shift, symbol: "shift")
    }
}

/// The shell supplies an authenticated session and source-bound renderer caret.
/// It must finish the old session's handoff before changing `session`. Disposal
/// instead follows interruption semantics and discards unsubmitted local input.
@MainActor
public struct NativeTerminalInputSurface: UIViewRepresentable {
    public let session: TerminalKeyboardSession
    public let caret: NativeTerminalCaret
    public var wantsKeyboard: Bool
    public var onFailure: @MainActor (Error) -> Void
    public var onPasteReview: (@MainActor (TerminalPasteReview) -> Void)?
    public var pasteDecision: NativeTerminalPasteDecision?
    @MainActor
    public final class Coordinator {
        private var sessionID: UUID?
        private var generation = UUID()
        private var callback: (@MainActor (Error) -> Void)?
        private var pending: Error?
        private var delivery: Task<Void, Never>?
        fileprivate func configure(sessionID: UUID, callback: @escaping @MainActor (Error) -> Void) {
            if self.sessionID != sessionID { invalidate(); self.sessionID = sessionID }
            self.callback = callback
        }
        fileprivate func report(_ error: Error, sessionID: UUID) {
            guard self.sessionID == sessionID else { return }
            if pending == nil { pending = error }
            guard delivery == nil else { return }
            let captured = generation
            // Exactly one coalesced delivery lives outside SwiftUI's update
            // callback. Repeated failed updates cannot create an error-task queue.
            delivery = Task { [weak self] in
                await Task.yield()
                guard let self, !Task.isCancelled, self.generation == captured else { return }
                let error = self.pending; self.pending = nil; self.delivery = nil
                if let error { self.callback?(error) }
            }
        }
        fileprivate func invalidate() {
            generation = UUID(); delivery?.cancel(); delivery = nil; pending = nil; callback = nil; sessionID = nil
        }
    }
    public init(session: TerminalKeyboardSession, caret: NativeTerminalCaret, wantsKeyboard: Bool,
                onFailure: @escaping @MainActor (Error) -> Void,
                onPasteReview: (@MainActor (TerminalPasteReview) -> Void)? = nil,
                pasteDecision: NativeTerminalPasteDecision? = nil) {
        self.session = session; self.caret = caret; self.wantsKeyboard = wantsKeyboard
        self.onFailure = onFailure; self.onPasteReview = onPasteReview
        self.pasteDecision = pasteDecision
    }
    public func makeCoordinator() -> Coordinator { Coordinator() }
    public func makeUIView(context: Context) -> NativeTerminalInputContainer { NativeTerminalInputContainer() }
    public func updateUIView(_ container: NativeTerminalInputContainer, context: Context) {
        let coordinator = context.coordinator, sessionID = session.id
        coordinator.configure(sessionID: sessionID, callback: onFailure)
        do {
            let input = try container.install(session)
            input.onFailure = { [weak coordinator] error in coordinator?.report(error, sessionID: sessionID) }
            input.onPasteReview = onPasteReview
            try input.updateCaret(caret)
            input.requestKeyboard(wantsKeyboard)
            if let pasteDecision, input.pendingPaste?.id == pasteDecision.id {
                switch pasteDecision {
                case .confirm(let id): try input.confirmPaste(id: id)
                case .cancel(let id): input.cancelPaste(id: id)
                }
            }
        } catch { coordinator.report(error, sessionID: sessionID) }
    }
    public static func dismantleUIView(_ container: NativeTerminalInputContainer, coordinator: Coordinator) {
        coordinator.invalidate(); container.input?.retire()
    }
}

public enum NativeTerminalPasteDecision {
    case confirm(UUID), cancel(UUID)
    fileprivate var id: UUID {
        switch self { case .confirm(let id), .cancel(let id): id }
    }
}

@MainActor
public final class NativeTerminalInputContainer: UIView {
    public private(set) var input: NativeTerminalInputView?
    fileprivate func install(_ session: TerminalKeyboardSession) throws -> NativeTerminalInputView {
        if let input, input.session.id == session.id { return input }
        if let input {
            guard input.session.phase == .retired else { throw TerminalKeyboardError.transitionInProgress }
            input.retire(); input.removeFromSuperview()
        }
        let replacement = try NativeTerminalInputView(session: session)
        replacement.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        replacement.frame = bounds; addSubview(replacement); input = replacement
        return replacement
    }
}

/// Holds the keyboard while focus moves from one terminal to the next. A
/// handoff retires the old responder before the new one exists; in between
/// this view is first responder, with the old one's keyboard traits and a
/// picture of its key row, so the keyboard does not move. It takes no input:
/// keys typed meanwhile are dropped, as they would be with no responder. The
/// next terminal takes the keyboard from it. If none does before `deadline`,
/// or on `release`, the keyboard goes down. It is a text view because iPad
/// gives a view that only takes keys a shorter keyboard than a terminal's.
@MainActor
public final class TerminalKeyboardHolder: UITextView {
    private let row = UIView()
    private let deadline: Duration
    private var holding = false, generation = 0

    public init(deadline: Duration = .milliseconds(1500)) {
        self.deadline = deadline
        super.init(frame: .zero, textContainer: nil)
        accessibilityElementsHidden = true
        backgroundColor = .clear; isScrollEnabled = false; writingToolsBehavior = .none
        row.autoresizingMask = [.flexibleWidth]
        NotificationCenter.default.addObserver(self, selector: #selector(deactivated),
                                               name: UIApplication.willResignActiveNotification, object: nil)
    }
    @available(*, unavailable)
    public required init?(coder: NSCoder) { nil }
    deinit { NotificationCenter.default.removeObserver(self) }

    public var isHolding: Bool { holding && isFirstResponder }
    public override var canBecomeFirstResponder: Bool { holding && super.canBecomeFirstResponder }
    public override func insertText(_ text: String) {}
    public override func deleteBackward() {}
    public override func setMarkedText(_ markedText: String?, selectedRange: NSRange) {}
    public override func canPerformAction(_ action: Selector, withSender sender: Any?) -> Bool { false }

    func hold(from input: NativeTerminalInputView, accessory: UIView?) -> Bool {
        guard window != nil, window === input.window else { return false }
        autocapitalizationType = input.autocapitalizationType; autocorrectionType = input.autocorrectionType
        spellCheckingType = input.spellCheckingType; smartQuotesType = input.smartQuotesType
        smartDashesType = input.smartDashesType; smartInsertDeleteType = input.smartInsertDeleteType
        keyboardType = input.keyboardType; keyboardAppearance = input.keyboardAppearance
        returnKeyType = input.returnKeyType
        row.subviews.forEach { $0.removeFromSuperview() }
        row.frame = .zero
        if let accessory, accessory.window != nil, accessory.bounds.height > 0 {
            row.frame = CGRect(origin: .zero, size: accessory.bounds.size)
            if let picture = accessory.snapshotView(afterScreenUpdates: false) {
                picture.frame = row.bounds; picture.autoresizingMask = [.flexibleWidth, .flexibleHeight]
                row.addSubview(picture)
            }
        }
        inputAccessoryView = row.bounds.height > 0 ? row : nil
        holding = true; generation += 1
        guard becomeFirstResponder() else { holding = false; return false }
        let held = generation
        Task { [weak self, deadline] in
            try? await Task.sleep(for: deadline)
            guard let self, self.generation == held else { return }
            self.release()
        }
        return true
    }
    /// Lets the keyboard go down now, unless a terminal already took it.
    public func release() {
        guard holding else { return }
        holding = false
        if isFirstResponder { _ = super.resignFirstResponder() }
    }
    public override func resignFirstResponder() -> Bool {
        let resigned = super.resignFirstResponder()
        if resigned { holding = false }
        return resigned
    }
    @objc private func deactivated() { release() }
}

#if canImport(MetalKit)
/// A real terminal display and text responder for one authenticated source.
/// The session driver feeds canonical FTSF snapshots through `submit`; this
/// view neither opens a connection nor substitutes a local ANSI implementation.
/// The displayed frame supplies the responder's caret, in the same coordinates.
@MainActor
public final class NativeTerminalView: UIView {
    public let source: TerminalSource
    public let renderer: NativeTerminalRenderView
    public private(set) var input: NativeTerminalInputView
    /// Keeps the keyboard up while a handoff moves input to another terminal.
    public weak var keyboardHolder: TerminalKeyboardHolder? {
        didSet { input.keyboardHolder = keyboardHolder }
    }
    public var onFailure: (@MainActor (Error) -> Void)?
    public var onPasteReview: (@MainActor (TerminalPasteReview) -> Void)? {
        didSet { bindPasteReview() }
    }
    /// Resigning or OS deactivation retires the exact input generation. A
    /// session owner can install a fresh focus on the SAME source once cleanup
    /// settles. The display and its authenticated channel remain independent.
    public var onInputRetired: (@MainActor () -> Void)?
    public var onKeyboardDismissed: (@MainActor () -> Void)?
    /// The owner applies this measured geometry to the canonical terminal and
    /// its SSH PTY, then submits the corresponding revised semantic frame.
    public var onViewportChange: (@MainActor (NativeTerminalViewport) -> Void)?
    /// The owner selects this history viewport on the canonical model (nil is
    /// the live screen) and submits the frame it produces. A one-finger
    /// vertical pan, the return-to-live control and typing over history ask.
    public var onHistoryViewportRequest: (@MainActor (Int64?) -> Void)?

    /// A drag over a screen without history (a full-screen program's): the
    /// owner turns that program's wheel `steps` notches (negative toward older
    /// output) over cell (column, row). Unset, such a drag does nothing.
    public var onRemoteScroll: (@MainActor (_ steps: Int, _ column: Int, _ row: Int) -> Void)?
    /// The program on screen has asked for the mouse: a tap clicks the cell
    /// under the finger through `onRemoteClick` instead of toggling the
    /// keyboard.
    private var remoteMouseGrabOverride: Bool?
    public var remoteMouseGrabbed: Bool {
        get { remoteMouseGrabOverride ?? renderer.admittedFrame?.mouseGrabbed ?? false }
        set {
            remoteMouseGrabOverride = newValue
            if !newValue { cancelHardwarePointer() }
        }
    }
    public var onRemoteClick: (@MainActor (_ column: Int, _ row: Int) -> Void)?
    /// Hardware buttons only. The callback captures the source/visit at binding;
    /// cancellation ends that original gesture even after the view loses focus.
    public var onRemotePointer: (@MainActor (TerminalPointerEvent, _ cancelled: Bool, TerminalKeyboardSession) -> Bool)?
    /// Rows of drag per wheel notch: a notch scrolls a program about three rows.
    private static let rowsPerNotch = 3

    private let liveButton = UIButton(type: .system)
    private let panDelegate = NativeTerminalHistoryPanDelegate()
    private var panAnchor: (top: Int64, history: TerminalRenderHistory)?
    private var localPan: (viewport: TerminalLocalViewport, geometry: UInt64, font: UInt64, alternate: Bool)?
    private var applyingLocalPan = false
    private var remoteScroll: (column: Int, row: Int, sent: Int, source: TerminalSource,
                               geometry: UInt64, font: UInt64, cellSize: CGSize,
                               viewport: TerminalLocalViewport, keyboardID: UUID)?
    private struct HardwarePointer {
        let gesture: UUID, button: TerminalPointerButton
        let frame: TerminalRenderFrame, viewport: TerminalLocalViewport, cellSize: CGSize
        let keyboard: TerminalKeyboardSession
        let send: @MainActor (TerminalPointerEvent, Bool, TerminalKeyboardSession) -> Bool
        var column: Int, row: Int, modifiers: TerminalKeyModifiers
    }
    private var hardwarePointer: HardwarePointer?
    private var lastHistoryRequest: Int64??
    private var lastCaret: NativeTerminalCaret?
    private var lastAppearance: (font: UIFont, foreground: UIColor)?
    private var retired = false
    private var wantsKeyboard = false
    private var hasActivated = false
    private var sceneActive = false
    public var isSceneActive: Bool { sceneActive && !retired }
    public private(set) var sceneActivityGeneration = UUID()

    /// A tap on the terminal while the keyboard is down: the owner brings a
    /// keyboard back (a tap while it is up puts it away).
    public var onKeyboardRequest: (@MainActor () -> Void)?
    public var onComposeCommand: (@MainActor () -> Void)? {
        didSet { input.onComposeCommand = onComposeCommand }
    }
    public var onDeferredAllowPaste: (@MainActor (String) -> Void)?
    /// The user changed the text size (pinch or ⌘+ / ⌘- / ⌘0); the owner keeps
    /// it for this terminal's later sessions and the others.
    public var onFontSizeChange: (@MainActor (Double) -> Void)?
    public var onLocalViewportChange: (@MainActor (Bool) -> Void)?
    public var localViewportEnabled: Bool { renderer.localViewportEnabled }
    /// The identity rail remains available while the canvas belongs to a
    /// deliberate local pan instead of machine or pane navigation.
    public var ownsViewportPan: Bool { localViewportEnabled }
    /// Each text-size change gives the renderer a new font revision; frames
    /// laid out for an older one are not drawn. The owner must hand this
    /// revision to the terminal model (TerminalModelRuntime.setFontRevision)
    /// so its next frames carry it.
    public var onFontRevision: (@MainActor (UInt64) -> Void)?
    /// Text sizes a pinch or key command can reach.
    public static let fontSizes: ClosedRange<Double> = 9...30
    /// The selected cells, by stable row; nil when nothing is selected.
    public private(set) var selection: TerminalTextSelection?
    public var fontPointSize: Double { renderer.configuration.fontPointSize }

    private let selectionOverlay = NativeTerminalSelectionOverlay()
    private let sizeBadge = UILabel()
    private lazy var editMenu = UIEditMenuInteraction(delegate: self)
    private let pasteboard: UIPasteboard?
    /// Press location used to anchor the edit menu when long-pressing without an active selection.
    private var editMenuAnchor: CGPoint?
    /// Rows the selection has covered while on screen, so it copies whole
    /// even after they scroll away. Bounded by TerminalTextSelection.maximumRows.
    private var selectionRows: [Int64: TerminalRenderRow] = [:]
    /// What a long press or handle drag is extending, and from where.
    private enum SelectionDrag { case word(TerminalTextSelection), handle(fixed: TerminalGridPoint, offset: CGPoint) }
    private var drag: SelectionDrag?
    private var dragPoint = CGPoint.zero
    /// Where the drag began: only a finger that moved toward an edge scrolls.
    private var dragOrigin = CGPoint.zero
    /// The width the selection was made at; a new width rewraps its rows.
    private var selectionColumns: Int?
    /// Stable row numbers can be reused on another screen or geometry. Keep
    /// the capture's source witness as well as its width while selecting.
    private var selectionCopyContext: TerminalRowCopyContext?
    private let touchFilter = NativeTerminalTouchFilter()
    private var autoScroll: Timer?
    private var theme: TerminalChromeTheme?
    private var themedPalette: UInt64?
    private var momentum: CADisplayLink?
    private var momentumVelocity = 0.0, momentumTop = 0.0, momentumTime: CFTimeInterval = 0
    private var momentumHistory: TerminalRenderHistory?
    private var pinchStart: Double?
    private var pinchApplied: CFTimeInterval = 0
    /// The fingers' spacing changed enough to be a pinch, not a two-finger swipe.
    private var pinchEngaged = false

    public convenience init(session: TerminalKeyboardSession, bundle: Bundle = .main,
                            configuration: NativeTerminalRenderConfiguration = .init(), readOnly: Bool = false) async throws {
        try await self.init(session: session, bundle: bundle, configuration: configuration,
                            readOnly: readOnly, drawables: NativeTerminalDrawables())
    }

    init(session: TerminalKeyboardSession, bundle: Bundle,
         configuration: NativeTerminalRenderConfiguration, readOnly: Bool,
         drawables: any NativeTerminalDrawableProviding,
         pasteboard: UIPasteboard? = nil) async throws {
        guard let source = session.originalFocus.source, session.acceptsInput else {
            throw TerminalKeyboardError.unavailable
        }
        let renderer = try await NativeTerminalRenderView(source: source, bundle: bundle,
                                                           configuration: configuration, drawables: drawables)
        guard !Task.isCancelled, session.acceptsInput else {
            renderer.retire()
            throw TerminalKeyboardError.unavailable
        }
        let input: NativeTerminalInputView
        do { input = try NativeTerminalInputView(session: session, readOnly: readOnly, pasteboard: pasteboard) }
        catch { renderer.retire(); throw error }
        self.source = source; self.renderer = renderer; self.input = input; self.pasteboard = pasteboard
        super.init(frame: .zero)
        clipsToBounds = true
        renderer.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        input.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        addSubview(renderer); addSubview(input); addSubview(selectionOverlay)
        bindInput()
        panDelegate.permitsLocalPan = { [weak self] in self?.ownsViewportPan == true }
        // One finger drags through history with momentum; a trackpad or
        // mouse wheel scrolls it too.
        let pan = UIPanGestureRecognizer(target: self, action: #selector(panned(_:)))
        pan.maximumNumberOfTouches = 1; pan.delegate = panDelegate
        pan.allowedScrollTypesMask = .all
        addGestureRecognizer(pan)
        // Indirect-pointer button motion has a separate press lifetime. Direct
        // fingers keep history scrolling, long-press selection and finite taps.
        let pointer = NativeTerminalPointerRecognizer(target: nil, action: nil)
        pointer.allowedTouchTypes = [NSNumber(value: UITouch.TouchType.indirectPointer.rawValue)]
        pointer.delegate = touchFilter
        pointer.onPointer = { [weak self] phase, button, point, modifiers in
            self?.handleHardwarePointer(phase, button: button, point: point, modifiers: modifiers) ?? false
        }
        pointer.onCancel = { [weak self] in self?.cancelHardwarePointer() }
        addGestureRecognizer(pointer)
        // Press and hold selects a word; keep dragging to select more. A
        // selection handle's touches are its own drag's.
        let press = UILongPressGestureRecognizer(target: self, action: #selector(pressed(_:)))
        press.minimumPressDuration = 0.35; press.delegate = touchFilter
        addGestureRecognizer(press)
        // A tap clears a selection, else shows or hides the keyboard.
        let tap = UITapGestureRecognizer(target: self, action: #selector(tapped(_:)))
        tap.delegate = touchFilter
        addGestureRecognizer(tap)
        addGestureRecognizer(UIPinchGestureRecognizer(target: self, action: #selector(pinched(_:))))
        for handle in [selectionOverlay.startHandle, selectionOverlay.endHandle] {
            handle.addGestureRecognizer(UIPanGestureRecognizer(target: self, action: #selector(handleDragged(_:))))
        }
        addInteraction(editMenu)
        sizeBadge.font = .monospacedDigitSystemFont(ofSize: 17, weight: .semibold)
        sizeBadge.textAlignment = .center; sizeBadge.textColor = .white
        sizeBadge.backgroundColor = UIColor.black.withAlphaComponent(0.6)
        sizeBadge.layer.cornerRadius = 12; sizeBadge.layer.masksToBounds = true
        sizeBadge.alpha = 0; sizeBadge.isUserInteractionEnabled = false
        addSubview(sizeBadge)
        var button = UIButton.Configuration.filled()
        button.image = UIImage(systemName: "arrow.down.to.line"); button.cornerStyle = .capsule
        liveButton.configuration = button
        liveButton.accessibilityLabel = "Return to live output"
        liveButton.isHidden = true
        liveButton.addAction(UIAction { [weak self] _ in self?.returnToLiveOutput() }, for: .touchUpInside)
        addSubview(liveButton)
        renderer.onFrameAdmitted = { [weak self] frame in
            guard let self, !self.retired else { return }
            self.liveButton.isHidden = frame.isLive
            self.frameAdmitted(frame)
        }
        renderer.onProjectionInvalidated = { [weak self] in
            guard let self, !self.retired else { return }
            // Our own drag retains its original translation anchor. Any
            // other transform (font, window, reveal, accessible pan) cancels
            // that capture before it can move a differently projected grid.
            if !self.applyingLocalPan { self.localPan = nil }
            self.remoteScroll = nil
            self.cancelHardwarePointer()
            self.clearSelection()
        }
        renderer.onLocalViewportChange = { [weak self] enabled in
            guard let self, !self.retired else { return }
            self.localPan = nil; self.panAnchor = nil; self.remoteScroll = nil
            self.cancelHardwarePointer()
            self.stopMomentum(); self.clearSelection()
            self.onLocalViewportChange?(enabled)
        }
        renderer.onCursorRevealRequest = { [weak self] in
            guard let self, self.isSceneActive, self.ownsViewportPan else { return false }
            self.revealCursor()
            return true
        }
        renderer.onFailure = { [weak self] error in
            guard let self, !self.retired else { return }
            self.onFailure?(error)
        }
        renderer.onAppearance = { [weak self] font, foreground in
            guard let self, !self.retired, self.sceneActive else { return }
            self.lastAppearance = (font, foreground)
            self.input.updateAppearance(font: font, foreground: foreground)
            // Local fit/resize can change cell metrics without changing the
            // semantic frame. Keep selection on the completed grid too.
            if self.renderer.pointerProjection != nil { self.drawSelection() }
        }
        renderer.onCaretUnavailable = { [weak self] in
            guard let self, !self.retired else { return }
            self.lastCaret = nil
            do { try self.input.invalidateRenderedCaret(source: self.source) }
            catch { self.onFailure?(error) }
        }
        renderer.onViewportChange = { [weak self] viewport in
            guard let self, !self.retired, viewport.source == self.source else { return }
            self.onViewportChange?(viewport)
        }
        renderer.onCaret = { [weak self] caret in
            guard let self, !self.retired, caret.source == self.source else { return }
            self.lastCaret = caret
            guard self.sceneActive, self.input.session.acceptsInput else { return }
            do {
                try self.input.updateCaret(caret)
                self.input.requestKeyboard(self.wantsKeyboard)
            } catch { self.onFailure?(error) }
        }
        NotificationCenter.default.addObserver(self, selector: #selector(sceneStateChanged(_:)),
                                               name: UIScene.didActivateNotification, object: nil)
        NotificationCenter.default.addObserver(self, selector: #selector(sceneStateChanged(_:)),
                                               name: UIScene.willDeactivateNotification, object: nil)
        NotificationCenter.default.addObserver(self, selector: #selector(applicationStateChanged(_:)),
                                               name: UIApplication.didBecomeActiveNotification, object: nil)
        NotificationCenter.default.addObserver(self, selector: #selector(applicationStateChanged(_:)),
                                               name: UIApplication.willResignActiveNotification, object: nil)
    }
    @available(*, unavailable)
    public required init?(coder: NSCoder) { fatalError("Use init(session:bundle:configuration:)") }
    deinit { NotificationCenter.default.removeObserver(self) }

    public override func hitTest(_ point: CGPoint, with event: UIEvent?) -> UIView? {
        guard let ordinary = super.hitTest(point, with: event) else { return nil }
        return renderer.displayRecoveryControl(at: convert(point, to: renderer), with: event) ?? ordinary
    }

    private func bindInput() {
        input.onComposeCommand = onComposeCommand
        input.onFailure = { [weak self] error in
            guard let self, !self.retired else { return }
            self.onFailure?(error)
        }
        bindPasteReview()
        input.canCopySelection = { [weak self] in self?.selection != nil }
        input.copySelection = { [weak self] in self?.copySelection() }
        if let theme { input.applyTheme(theme) }
        input.onRetired = { [weak self] in
            guard let self, !self.retired else { return }
            self.cancelHardwarePointer()
            self.wantsKeyboard = false
            self.onInputRetired?()
        }
        input.onKeyboardDismissed = { [weak self] in
            guard let self, self.isSceneActive else { return }
            self.onKeyboardDismissed?()
        }
        input.onInputWithoutProjection = { [weak self] in
            guard let self, !self.retired, self.sceneActive, !self.renderer.isDisplayStalled,
                  let frame = self.renderer.admittedFrame else { return false }
            // A resize or new text size redraws the live screen it shows.
            if frame.isLive {
                if self.ownsViewportPan { self.revealCursor() }
                return true
            }
            self.returnToLiveOutput()
            return false
        }
        input.onPasteAwaitingProjection = { [weak self] in
            guard let self, !self.retired, self.sceneActive, !self.renderer.isDisplayStalled,
                  let frame = self.renderer.admittedFrame else { return false }
            return frame.source == self.source && frame.isLive
        }
        input.onDeferredAllowPaste = { [weak self] text in
            guard let self, !self.retired else { return }
            self.onDeferredAllowPaste?(text)
        }
    }

    /// Moves the shown rows by `rows` (negative is older history), within the
    /// history range of the last admitted frame.
    public func scrollHistory(byRows rows: Int) {
        guard !retired, let frame = renderer.admittedFrame, let history = frame.history else { return }
        let top = min(max(frame.viewportFirst + Int64(rows), history.first), history.live)
        // At either end there is nothing further to show, and no frame to ask for.
        guard top != frame.viewportFirst else { return }
        lastHistoryRequest = nil
        requestHistory(top: top, within: history)
    }
    public func returnToLiveOutput() {
        guard !retired else { return }
        stopMomentum()
        lastHistoryRequest = .some(nil)
        onHistoryViewportRequest?(nil)
    }
    private func requestHistory(top: Int64, within history: TerminalRenderHistory) {
        let clamped = min(max(top, history.first), history.live)
        let target = clamped == history.live ? nil : clamped
        guard lastHistoryRequest != .some(target) else { return }
        lastHistoryRequest = .some(target)
        onHistoryViewportRequest?(target)
    }
    @objc private func panned(_ pan: UIPanGestureRecognizer) {
        guard isSceneActive else { return }
        if ownsViewportPan { panLocalViewport(pan); return }
        let rowHeight = renderer.cellSize?.height ?? 0
        switch pan.state {
        case .began:
            stopMomentum()
            editMenuAnchor = nil
            editMenu.dismissMenu()
            lastHistoryRequest = nil
            panAnchor = nil; remoteScroll = nil
            guard let frame = renderer.admittedFrame else { return }
            if let history = frame.history, history.first < history.live,
               !frame.isLive || !remoteMouseGrabbed {
                panAnchor = (frame.viewportFirst, history)
            } else if frame.isLive, onRemoteScroll != nil,
                      remoteMouseGrabbed || frame.alternateScreen,
                      let projection = renderer.pointerProjection,
                      projection.frame.isLive, projection.cellSize.width > 0, projection.cellSize.height > 0 {
                // A live mouse-grabbing program owns scrolling even if the
                // terminal also has history. History inspection stays local.
                let cell = projection.cellSize
                let point = pan.location(in: self)
                guard let hit = projection.viewport.cell(atX: Double(point.x), y: Double(point.y)) else { return }
                remoteScroll = (hit.column, hit.row, 0,
                                projection.frame.source, projection.frame.geometryRevision,
                                projection.frame.fontRevision, cell, projection.viewport, input.session.id)
            }
        case .changed:
            if let remote = remoteScroll {
                guard let projection = renderer.pointerProjection,
                      projection.frame.isLive, projection.frame.source == remote.source,
                      projection.frame.geometryRevision == remote.geometry,
                      projection.frame.fontRevision == remote.font,
                      projection.cellSize == remote.cellSize, projection.viewport == remote.viewport,
                      input.session.id == remote.keyboardID else {
                    remoteScroll = nil; return
                }
                // Dragging down shows older rows: the wheel turns up.
                let rows = Int((pan.translation(in: self).y / remote.cellSize.height).rounded(.towardZero))
                let notches = -rows / Self.rowsPerNotch
                if notches != remote.sent {
                    onRemoteScroll?(notches - remote.sent, remote.column, remote.row)
                    remoteScroll?.sent = notches
                }
                return
            }
            guard let anchor = panAnchor, rowHeight > 0 else { return }
            // Dragging down reveals older rows above, one row per row height.
            let moved = pan.translation(in: self).y / rowHeight
            requestHistory(top: anchor.top - Int64(moved.rounded(.towardZero)), within: anchor.history)
        case .ended:
            // A flick keeps going and slows like any iOS list.
            if let anchor = panAnchor, rowHeight > 0 {
                let top = Double(anchor.top) - Double(pan.translation(in: self).y / rowHeight)
                startMomentum(top: top, velocity: Double(pan.velocity(in: self).y / rowHeight), history: anchor.history)
            }
            panAnchor = nil; remoteScroll = nil
        default: panAnchor = nil; remoteScroll = nil
        }
    }

    private func panLocalViewport(_ pan: UIPanGestureRecognizer) {
        switch pan.state {
        case .began:
            stopMomentum(); clearSelection(); panAnchor = nil; remoteScroll = nil; localPan = nil
            guard let projection = renderer.pointerProjection else { return }
            localPan = (projection.viewport, projection.frame.geometryRevision,
                        projection.frame.fontRevision, projection.frame.alternateScreen)
        case .changed, .ended:
            guard let captured = localPan, let frame = renderer.admittedFrame,
                  frame.geometryRevision == captured.geometry, frame.fontRevision == captured.font,
                  frame.alternateScreen == captured.alternate else { localPan = nil; return }
            let translation = pan.translation(in: self)
            if let offset = captured.viewport.panning(byX: Double(translation.x), y: Double(translation.y)) {
                do {
                    applyingLocalPan = true
                    defer { applyingLocalPan = false }
                    try renderer.setLocalViewportOffset(offset)
                }
                catch { onFailure?(error) }
            }
            if pan.state == .ended { localPan = nil }
        default: localPan = nil
        }
    }

    /// Switch only this shared-grid presentation. The renderer retains the
    /// drawable's bounds and suppresses viewport/PTY proposals in both modes.
    public func setLocalViewportEnabled(_ enabled: Bool) {
        guard !retired else { return }
        do { try renderer.setLocalViewportEnabled(enabled) }
        catch { onFailure?(error) }
    }

    public func revealCursor() {
        guard !retired, ownsViewportPan else { return }
        localPan = nil; panAnchor = nil; remoteScroll = nil
        stopMomentum(); clearSelection()
        if renderer.admittedFrame?.isLive == false { returnToLiveOutput() }
        do { try renderer.revealLocalCursor() }
        catch { onFailure?(error) }
    }

    // MARK: Momentum

    /// The display link's target, on the main run loop; it holds the view weakly.
    @MainActor
    private final class Ticker: NSObject {
        weak var view: NativeTerminalView?
        @objc func tick(_ link: CADisplayLink) { view?.momentumTick(link) }
    }

    /// `velocity` is rows per second, positive toward older rows.
    private func startMomentum(top: Double, velocity: Double, history: TerminalRenderHistory) {
        stopMomentum()
        guard abs(velocity) > 4 else { return }
        momentumTop = top; momentumVelocity = velocity; momentumHistory = history
        momentumTime = CACurrentMediaTime()
        let ticker = Ticker(); ticker.view = self
        let link = CADisplayLink(target: ticker, selector: #selector(Ticker.tick(_:)))
        link.add(to: .main, forMode: .common)
        momentum = link
    }

    private func stopMomentum() {
        momentum?.invalidate(); momentum = nil; momentumHistory = nil
    }

    fileprivate func momentumTick(_ link: CADisplayLink) {
        guard !retired, let history = momentumHistory else { stopMomentum(); return }
        let now = link.timestamp, elapsed = min(max(now - momentumTime, 0), 1.0 / 30)
        momentumTime = now
        momentumTop -= momentumVelocity * elapsed
        // UIScrollView's normal deceleration: 0.998 per millisecond.
        momentumVelocity *= pow(0.998, elapsed * 1000)
        let clamped = min(max(momentumTop, Double(history.first)), Double(history.live))
        requestHistory(top: Int64(clamped.rounded()), within: history)
        if abs(momentumVelocity) < 2 || clamped != momentumTop { stopMomentum() }
    }

    /// Production gesture state machine, also exercised by hosted UIKit tests.
    /// A new projection never reinterprets coordinates from an old capture.
    @discardableResult
    func handleHardwarePointer(_ phase: TerminalPointerPhase, button: TerminalPointerButton,
                               point: CGPoint, modifiers: TerminalKeyModifiers = []) -> Bool {
        if phase == .down {
            guard hardwarePointer == nil, isSceneActive, !input.isReadOnly,
                  input.session.acceptsPointer, remoteMouseGrabbed,
                  let projection = renderer.pointerProjection, projection.frame.isLive,
                  let send = onRemotePointer,
                  let hit = projection.viewport.cell(atX: Double(point.x), y: Double(point.y)),
                  let event = try? TerminalPointerEvent(action: .button(.down, button, gesture: UUID()),
                      column: hit.column, row: hit.row, frame: projection.frame, modifiers: modifiers),
                  let gesture = event.gestureID, send(event, false, input.session) else { return false }
            stopMomentum(); clearSelection()
            hardwarePointer = HardwarePointer(gesture: gesture, button: button, frame: projection.frame,
                viewport: projection.viewport, cellSize: projection.cellSize, keyboard: input.session,
                send: send, column: hit.column, row: hit.row, modifiers: modifiers)
            return true
        }
        guard var capture = hardwarePointer, capture.button == button else { return false }
        guard isSceneActive, !input.isReadOnly, input.session === capture.keyboard,
              input.session.acceptsPointer, remoteMouseGrabbed,
              let projection = renderer.pointerProjection, projection.frame.isLive,
              projection.frame.source == capture.frame.source,
              projection.frame.geometryRevision == capture.frame.geometryRevision,
              projection.frame.fontRevision == capture.frame.fontRevision,
              projection.frame.alternateScreen == capture.frame.alternateScreen,
              projection.viewport == capture.viewport, projection.cellSize == capture.cellSize else {
            cancelHardwarePointer(); return false
        }
        let hit = projection.viewport.cell(atX: Double(point.x), y: Double(point.y))
        if let hit { capture.column = hit.column; capture.row = hit.row }
        capture.modifiers = modifiers
        if phase == .move, (hit == nil || (capture.column == hardwarePointer?.column
            && capture.row == hardwarePointer?.row && capture.modifiers == hardwarePointer?.modifiers)) { return true }
        guard let event = try? TerminalPointerEvent(action: .button(phase, button, gesture: capture.gesture),
            column: capture.column, row: capture.row, frame: capture.frame, modifiers: modifiers) else {
            cancelHardwarePointer(); return false
        }
        if phase == .up, let previous = hardwarePointer,
           capture.column != previous.column || capture.row != previous.row || capture.modifiers != previous.modifiers {
            if let motion = try? TerminalPointerEvent(action: .button(.move, button, gesture: capture.gesture),
                column: capture.column, row: capture.row, frame: capture.frame, modifiers: modifiers) {
                _ = capture.send(motion, false, capture.keyboard)
            }
        }
        if !capture.send(event, false, capture.keyboard) {
            cancelHardwarePointer()
            return false
        }
        hardwarePointer = phase == .up ? nil : capture
        return true
    }

    func cancelHardwarePointer() {
        guard let capture = hardwarePointer else { return }
        hardwarePointer = nil
        if let release = try? TerminalPointerEvent(action: .button(.up, capture.button, gesture: capture.gesture),
            column: capture.column, row: capture.row, frame: capture.frame, modifiers: capture.modifiers) {
            _ = capture.send(release, true, capture.keyboard)
        }
    }

    // MARK: Taps, text size

    @objc private func tapped(_ tap: UITapGestureRecognizer) {
        guard isSceneActive else { return }
        stopMomentum()
        if selection != nil { clearSelection(); return }
        if editMenuAnchor != nil {
            editMenuAnchor = nil
            editMenu.dismissMenu()
        }
        // A program that asked for the mouse takes the tap as a click; the
        // keyboard has its own button then.
        if remoteMouseGrabbed, renderer.admittedFrame?.isLive == true, let onRemoteClick {
            guard let projection = renderer.pointerProjection, projection.frame.isLive,
                  projection.cellSize.width > 0, projection.cellSize.height > 0 else {
                onFailure?(TerminalKeyboardError.unavailable)
                return
            }
            let point = tap.location(in: self)
            guard let hit = projection.viewport.cell(atX: Double(point.x), y: Double(point.y)) else { return }
            onRemoteClick(hit.column, hit.row)
            return
        }
        // A link shows where it goes, with Open and Copy Link, instead.
        if showLink(at: tap.location(in: self)) { return }
        if !input.isFirstResponder { onKeyboardRequest?() }
        // With a hardware keyboard there is no on-screen keyboard to put
        // away, and resigning would only stop the typing.
        else if GCKeyboard.coalesced == nil { input.hideKeyboard() }
    }

    @objc private func pinched(_ pinch: UIPinchGestureRecognizer) {
        guard !retired else { return }
        switch pinch.state {
        case .began:
            stopMomentum(); clearSelection()
            pinchStart = fontPointSize; pinchEngaged = false
        case .changed:
            guard let start = pinchStart, pinch.scale > 0 else { return }
            // Fingers swiping sideways drift a little apart or together; only
            // a clear change of spacing is a pinch.
            guard pinchEngaged || abs(log(Double(pinch.scale))) > 0.08 else { return }
            pinchEngaged = true
            if renderer.configuration.fitsRemoteGrid, !localViewportEnabled { setLocalViewportEnabled(true) }
            let size = Self.clampedFontSize(start * Double(pinch.scale))
            showSizeBadge(size)
            // A few local text updates per second keep the pinch live. Shared
            // grids retain their remote size; only a controlling view proposes
            // a different PTY geometry through its existing owner.
            let now = CACurrentMediaTime()
            if now - pinchApplied > 0.12 { pinchApplied = now; applyFontSize(size, notify: false) }
        case .ended:
            if pinchEngaged, let start = pinchStart, pinch.scale > 0 {
                applyFontSize(start * Double(pinch.scale), notify: true)
            }
            pinchStart = nil; pinchEngaged = false; hideSizeBadge()
        default:
            // Interrupted: keep the size shown so far, everywhere.
            if pinchEngaged { applyFontSize(fontPointSize, notify: true) }
            pinchStart = nil; pinchEngaged = false; hideSizeBadge()
        }
    }

    private static func clampedFontSize(_ size: Double) -> Double {
        let half = (size * 2).rounded() / 2
        return min(max(half, fontSizes.lowerBound), fontSizes.upperBound)
    }

    /// Shows this terminal's text at `size` points (half-point steps within
    /// `fontSizes`); the owner applies the cells that now fit, as on rotation.
    public func setFontPointSize(_ size: Double) { applyFontSize(size, notify: false) }

    /// An appearance change uses the same canonical revision barrier as zoom.
    /// A color-theme switch cannot leave caret/selection geometry bound to the
    /// old face, or reset the user's phone-local point size.
    public func setFont(_ font: TerminalFontResolution) {
        guard !retired else { return }
        var configuration = renderer.configuration
        guard configuration.fontName != font.primary.postScriptName
                || configuration.fallbackFontNames != font.fallbackNames else { return }
        configuration.fontName = font.primary.postScriptName
        configuration.fallbackFontNames = font.fallbackNames
        applyTypography(configuration)
    }

    private func applyFontSize(_ size: Double, notify: Bool) {
        guard !retired else { return }
        guard size.isFinite else { onFailure?(TerminalRenderError.capacity); return }
        if notify, renderer.configuration.fitsRemoteGrid, !localViewportEnabled { setLocalViewportEnabled(true) }
        let clamped = Self.clampedFontSize(size)
        var configuration = renderer.configuration
        if configuration.fontPointSize != clamped {
            configuration.fontPointSize = clamped
            applyTypography(configuration)
        }
        if notify { onFontSizeChange?(clamped) }
    }

    private func applyTypography(_ desired: NativeTerminalRenderConfiguration) {
        var configuration = desired
        guard configuration.fontRevision < UInt64.max else { onFailure?(TerminalRenderError.exhausted); return }
        configuration.fontRevision += 1
        do {
            try renderer.updateConfiguration(configuration)
            clearSelection()
            onFontRevision?(configuration.fontRevision)
        } catch { onFailure?(error) }
    }

    private func showSizeBadge(_ size: Double) {
        sizeBadge.text = size == size.rounded() ? "\(Int(size)) pt" : String(format: "%.1f pt", size)
        bringSubviewToFront(sizeBadge)
        UIView.animate(withDuration: 0.12) { self.sizeBadge.alpha = 1 }
    }
    private func hideSizeBadge() {
        UIView.animate(withDuration: 0.4, delay: 0.5) { self.sizeBadge.alpha = 0 }
    }

    public override var keyCommands: [UIKeyCommand]? {
        [UIKeyCommand(title: "Bigger Text", action: #selector(biggerText), input: "+", modifierFlags: .command),
         UIKeyCommand(input: "=", modifierFlags: .command, action: #selector(biggerText)),
         UIKeyCommand(title: "Smaller Text", action: #selector(smallerText), input: "-", modifierFlags: .command),
         UIKeyCommand(title: "Actual Size", action: #selector(actualSize), input: "0", modifierFlags: .command)]
    }
    @objc public func biggerText() { applyFontSize(fontPointSize + 1, notify: true) }
    @objc public func smallerText() { applyFontSize(fontPointSize - 1, notify: true) }
    @objc public func actualSize() { applyFontSize(NativeTerminalRenderConfiguration().fontPointSize, notify: true) }

    // MARK: Selection

    /// The cell under `point`, by stable row; points past the edges clamp.
    private func gridPoint(at point: CGPoint, clamping: Bool = true) -> TerminalGridPoint? {
        guard let projection = renderer.pointerProjection,
              let hit = projection.viewport.cell(atX: Double(point.x), y: Double(point.y), clamping: clamping),
              projection.frame.lines.indices.contains(hit.row) else { return nil }
        return TerminalGridPoint(row: projection.frame.lines[hit.row].stableIndex, column: hit.column)
    }

    @objc private func pressed(_ press: UILongPressGestureRecognizer) {
        guard !retired else { return }
        let point = press.location(in: self)
        dragPoint = point
        switch press.state {
        case .began:
            stopMomentum()
            editMenu.dismissMenu()
            editMenuAnchor = point
            guard let grid = gridPoint(at: point), let frame = renderer.admittedFrame,
                  let row = frame.lines.first(where: { $0.stableIndex == grid.row }) else {
                drag = nil
                setSelection(nil)
                TerminalFeedback.changed()
                return
            }
            dragOrigin = point
            let word = TerminalTextSelection.word(at: grid.column, in: row, columns: frame.columns)
            drag = .word(word)
            setSelection(word)
            TerminalFeedback.changed()
            startAutoScroll()
        case .changed:
            extendDrag()
        case .ended:
            if drag != nil {
                finishDrag()
            } else {
                editMenuAnchor = point
                showEditMenu()
            }
        default:
            autoScroll?.invalidate(); autoScroll = nil
            if drag != nil {
                finishDrag()
            } else {
                editMenuAnchor = nil
            }
        }
    }

    @objc private func handleDragged(_ pan: UIPanGestureRecognizer) {
        guard !retired, let handle = pan.view as? NativeTerminalSelectionOverlay.SelectionHandle,
              let current = selection, let projection = renderer.pointerProjection else { return }
        let frame = projection.frame
        let point = pan.location(in: self)
        dragPoint = point
        switch pan.state {
        case .began:
            editMenu.dismissMenu()
            dragOrigin = point
            // Keep the finger's offset from the cell it grabbed, so the end
            // under the knob does not jump to the knob's position.
            let moving = handle.atStart ? current.start : current.end
            guard let index = frame.lines.firstIndex(where: { $0.stableIndex == moving.row }),
                  let rect = projection.viewport.rectangle(column: moving.column, row: index) else { return }
            let center = CGPoint(x: rect.x + rect.width / 2, y: rect.y + rect.height / 2)
            drag = .handle(fixed: handle.atStart ? current.end : current.start,
                           offset: CGPoint(x: center.x - point.x, y: center.y - point.y))
            startAutoScroll()
        case .changed: extendDrag()
        default: finishDrag()
        }
    }

    private func extendDrag() {
        guard let drag else { return }
        switch drag {
        case .word(let word):
            guard let grid = gridPoint(at: dragPoint) else { return }
            let next = grid < word.start ? TerminalTextSelection(grid, word.end)
                                         : TerminalTextSelection(word.start, max(grid, word.end))
            if next != selection { setSelection(next); TerminalFeedback.changed() }
        case let .handle(fixed, offset):
            guard let grid = gridPoint(at: CGPoint(x: dragPoint.x + offset.x, y: dragPoint.y + offset.y)) else { return }
            let next = TerminalTextSelection(fixed, grid)
            if next != selection { setSelection(next); TerminalFeedback.changed() }
        }
    }

    private func finishDrag() {
        autoScroll?.invalidate(); autoScroll = nil
        guard drag != nil else { return }
        drag = nil
        showEditMenu()
    }

    /// Holding a selection drag near the top or bottom edge scrolls history,
    /// and the selection follows the rows that pass under the finger.
    private func startAutoScroll() {
        autoScroll?.invalidate()
        autoScroll = Timer.scheduledTimer(withTimeInterval: 0.08, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated { self?.autoScrollTick() }
        }
    }
    private func autoScrollTick() {
        guard !ownsViewportPan, drag != nil, let cell = renderer.cellSize else { return }
        let edge = max(cell.height, 24)
        // A press that starts at an edge selects there; the finger has to
        // move toward the edge to scroll.
        if dragPoint.y < edge, dragPoint.y < dragOrigin.y - cell.height / 2 { scrollHistory(byRows: -1) }
        else if dragPoint.y > bounds.height - edge, dragPoint.y > dragOrigin.y + cell.height / 2 { scrollHistory(byRows: 1) }
    }

    private func setSelection(_ value: TerminalTextSelection?) {
        if value != nil {
            guard let frame = renderer.admittedFrame, frame.flags & 8 == 0 else { return }
        }
        selection = value
        if value == nil { selectionRows.removeAll(); selectionColumns = nil; selectionCopyContext = nil }
        else {
            if selectionColumns == nil {
                selectionColumns = renderer.admittedFrame?.columns
                selectionCopyContext = renderer.admittedFrame?.lines.first?.copyContext
            }
            captureSelectionRows()
        }
        drawSelection()
    }

    public func clearSelection() {
        guard selection != nil || drag != nil || editMenuAnchor != nil else { return }
        drag = nil; editMenuAnchor = nil; autoScroll?.invalidate(); autoScroll = nil
        editMenu.dismissMenu()
        setSelection(nil)
    }

    /// Selects every row on screen.
    public func selectScreen() {
        guard let frame = renderer.admittedFrame, frame.flags & 8 == 0,
              let first = frame.lines.first, let last = frame.lines.last else { return }
        setSelection(TerminalTextSelection(TerminalGridPoint(row: first.stableIndex, column: 0),
                                           TerminalGridPoint(row: last.stableIndex, column: frame.columns - 1)))
        showEditMenu()
    }

    /// Copies the selected text as it reads on screen, then clears the
    /// selection. Like the Select Output panel's copies, it stays on this
    /// device and expires after two minutes.
    public func copySelection() {
        guard let selection, let frame = renderer.admittedFrame, frame.flags & 8 == 0 else { return }
        captureSelectionRows()
        let text = selection.text(rows: selectionRows, columns: frame.columns)
        guard !text.isEmpty, text.utf8.count <= 1 << 20 else { return }
        UIPasteboard.general.setItems([["public.utf8-plain-text": text]],
            options: [.localOnly: true, .expirationDate: Date().addingTimeInterval(120)])
        TerminalFeedback.copied()
        clearSelection()
    }

    private func captureSelectionRows() {
        guard let selection, let frame = renderer.admittedFrame, frame.flags & 8 == 0 else { return }
        for row in frame.lines where row.stableIndex >= selection.start.row && row.stableIndex <= selection.end.row {
            selectionRows[row.stableIndex] = row
        }
        if selectionRows.count > Int(TerminalTextSelection.maximumRows) {
            selectionRows = selectionRows.filter { $0.key >= selection.start.row && $0.key <= selection.end.row }
        }
    }

    private func drawSelection() {
        let projection = renderer.pointerProjection
        selectionOverlay.show(selection, frame: projection?.frame, cell: projection?.cellSize,
            tint: theme?.accent ?? tintColor,
            origin: projection.map { CGPoint(x: $0.viewport.originX, y: $0.viewport.originY) } ?? .zero)
    }

    /// Shows the link under `point`, if there is one: where it goes, then
    /// Open and Copy Link. Nothing opens without a second, deliberate tap.
    func showLink(at point: CGPoint) -> Bool {
        guard let grid = gridPoint(at: point, clamping: false), let projection = renderer.pointerProjection,
              let link = TerminalLink.at(grid, in: projection.frame),
              let row = projection.frame.lines.firstIndex(where: { $0.stableIndex == grid.row }),
              let rectangle = projection.viewport.rectangle(column: grid.column, row: row),
              let clipped = projection.viewport.clipped(rectangle) else { return false }
        // This terminal's own controller: a key-window lookup could show it
        // in another scene.
        var responder: UIResponder? = self
        while responder != nil && !(responder is UIViewController) { responder = responder?.next }
        guard let presenter = responder as? UIViewController, presenter.viewIfLoaded?.window === window,
              presenter.presentedViewController == nil else { return false }
        let cell = CGRect(x: clipped.x, y: clipped.y, width: clipped.width, height: clipped.height)
        presenter.present(linkSheet(for: link, from: cell), animated: true)
        return true
    }

    /// The link's destination, exactly as the terminal holds it, with Open
    /// (web and mail addresses only), Copy Link and Cancel.
    func linkSheet(for link: TerminalLink, from cell: CGRect) -> UIAlertController {
        let sheet = UIAlertController(title: nil, message: link.destination, preferredStyle: .actionSheet)
        if let url = link.openableURL {
            sheet.addAction(UIAlertAction(title: "Open", style: .default) { [weak self] _ in
                self?.window?.windowScene?.open(url, options: nil)
            })
        }
        sheet.addAction(UIAlertAction(title: "Copy Link", style: .default) { _ in
            UIPasteboard.general.setItems([["public.utf8-plain-text": link.destination]],
                options: [.localOnly: true, .expirationDate: Date().addingTimeInterval(120)])
            TerminalFeedback.copied()
        })
        sheet.addAction(UIAlertAction(title: "Cancel", style: .cancel))
        sheet.popoverPresentationController?.sourceView = self
        sheet.popoverPresentationController?.sourceRect = cell
        return sheet
    }

    private var canSelectScreen: Bool {
        guard !retired, let frame = renderer.admittedFrame, frame.flags & 8 == 0 else { return false }
        return !frame.lines.isEmpty
    }

    private var canOfferPaste: Bool {
        !retired && input.canPerformAction(#selector(UIResponderStandardEditActions.paste(_:)), withSender: nil)
    }

    public override func canPerformAction(_ action: Selector, withSender sender: Any?) -> Bool {
        if action == #selector(UIResponderStandardEditActions.paste(_:)) {
            return !retired && input.canPerformAction(action, withSender: sender)
        }
        if action == #selector(UIResponderStandardEditActions.copy(_:)) {
            return !retired && selection != nil
        }
        if action == #selector(UIResponderStandardEditActions.selectAll(_:)) {
            return canSelectScreen
        }
        return false
    }

    public override func copy(_ sender: Any?) {
        guard !retired else { return }
        copySelection()
    }

    public override func paste(_ sender: Any?) {
        guard !retired else { return }
        clearSelection()
        input.paste(sender)
    }

    public override func selectAll(_ sender: Any?) {
        guard !retired else { return }
        selectScreen()
    }

    private func showEditMenu() {
        guard !retired, selection != nil || canOfferPaste || canSelectScreen else { return }
        let anchor: CGPoint
        if selection != nil, let bounds = selectionOverlay.selectionBounds {
            let visible = bounds.intersection(self.bounds)
            anchor = visible.isNull ? CGPoint(x: self.bounds.midX, y: self.bounds.midY) : CGPoint(x: visible.midX, y: visible.minY)
        } else if let point = editMenuAnchor {
            anchor = CGPoint(x: min(max(point.x, bounds.minX), bounds.maxX),
                             y: min(max(point.y, bounds.minY), bounds.maxY))
        } else {
            return
        }
        editMenu.presentEditMenu(with: UIEditMenuConfiguration(identifier: nil, sourcePoint: anchor))
    }

    /// Each admitted frame recolors the chrome when the palette changed, and
    /// moves a selection with its rows as output or scrolling shifts them.
    private func frameAdmitted(_ frame: TerminalRenderFrame) {
        if let capture = hardwarePointer,
           !frame.isLive || !remoteMouseGrabbed || frame.source != capture.frame.source
            || frame.geometryRevision != capture.frame.geometryRevision || frame.fontRevision != capture.frame.fontRevision
            || frame.alternateScreen != capture.frame.alternateScreen { cancelHardwarePointer() }
        if !frame.isLive { input.cancelDeferredPaste() }
        if let localPan, localPan.geometry != frame.geometryRevision || localPan.font != frame.fontRevision
            || localPan.alternate != frame.alternateScreen { self.localPan = nil }
        if themedPalette != frame.paletteRevision || theme == nil, let next = TerminalChromeTheme(frame: frame) {
            themedPalette = frame.paletteRevision
            if next != theme {
                theme = next
                input.applyTheme(next)
                liveButton.configuration?.baseBackgroundColor = next.accent
                liveButton.configuration?.baseForegroundColor = TerminalChromeTheme.label(on: next.accent)
            }
        }
        guard selection != nil else { return }
        // A new source, screen or geometry no longer holds the selected cells,
        // even when it happens to have the same number of columns.
        if let columns = selectionColumns, columns != frame.columns { clearSelection(); return }
        if let context = selectionCopyContext,
           context.source != frame.source || context.geometryRevision != frame.geometryRevision
            || context.alternateScreen != frame.alternateScreen { clearSelection(); return }
        captureSelectionRows()
        if drag != nil { extendDrag() }
        drawSelection()
    }
    private func bindPasteReview() {
        guard !retired, onPasteReview != nil else {
            input.onPasteReview = nil
            input.cancelDeferredPaste()
            if let pending = input.pendingPaste { input.cancelPaste(id: pending.id) }
            return
        }
        input.onPasteReview = { [weak self] review in
            guard let self, !self.retired, review.keyboardID == self.input.session.id else { return }
            self.onPasteReview?(review)
        }
    }
    public override func layoutSubviews() {
        super.layoutSubviews()
        renderer.frame = bounds; input.frame = bounds; selectionOverlay.frame = bounds
        liveButton.frame = CGRect(x: bounds.maxX - 60, y: bounds.maxY - 60, width: 48, height: 48)
        sizeBadge.frame = CGRect(x: bounds.midX - 50, y: bounds.midY - 20, width: 100, height: 40)
        drawSelection()
    }
    public override func didMoveToWindow() {
        super.didMoveToWindow()
        updateSceneActivity()
    }
    @objc private func sceneStateChanged(_ notification: Notification) {
        guard let scene = notification.object as? UIScene, scene === window?.windowScene else { return }
        // willDeactivate arrives before activationState necessarily changes.
        if notification.name == UIScene.willDeactivateNotification { setSceneActive(false) }
        else { updateSceneActivity() }
    }
    @objc private func applicationStateChanged(_ notification: Notification) {
        if notification.name == UIApplication.willResignActiveNotification { setSceneActive(false) }
        else { updateSceneActivity() }
    }
    private func updateSceneActivity() {
        setSceneActive(window?.windowScene?.activationState == .foregroundActive
                       && UIApplication.shared.applicationState == .active)
    }
    /// Inactivity stops frame submission and discards unsubmitted composition.
    /// Resumption never revives an old keyboard focus or reconnects a transport.
    public func setSceneActive(_ active: Bool) {
        guard !retired else { return }
        if sceneActive != active { sceneActivityGeneration = UUID() }
        if !active { cancelHardwarePointer() }
        sceneActive = active
        renderer.setSceneActive(active)
        if active { hasActivated = true }
        else if hasActivated {
            panAnchor = nil; remoteScroll = nil; localPan = nil; stopMomentum()
            editMenuAnchor = nil; editMenu.dismissMenu()
            wantsKeyboard = false; input.retire()
        }
    }
    public func submit(_ bytes: Data, source: TerminalSource) throws {
        guard !retired else { throw TerminalInputError.unavailable }
        guard source == self.source else { throw TerminalInputError.stale }
        try renderer.submit(bytes, source: source)
    }
    public func requestKeyboard(_ visible: Bool) {
        guard !retired else { return }
        wantsKeyboard = visible && !input.isReadOnly
        if wantsKeyboard, ownsViewportPan { revealCursor() }
        if !wantsKeyboard || sceneActive { input.requestKeyboard(wantsKeyboard) }
    }
    /// The caller owns the coordinator and creates the replacement focus only
    /// after the previous generation's asynchronous cleanup has settled.
    public func replaceInputSession(_ session: TerminalKeyboardSession) throws {
        guard !retired, session.acceptsInput else { throw TerminalKeyboardError.unavailable }
        guard session.originalFocus.source == source else { throw TerminalInputError.stale }
        guard input.session.phase == .retired else { throw TerminalKeyboardError.transitionInProgress }
        cancelHardwarePointer()
        let replacement = try NativeTerminalInputView(session: session, readOnly: input.isReadOnly, pasteboard: pasteboard)
        if let appearance = lastAppearance {
            replacement.updateAppearance(font: appearance.font, foreground: appearance.foreground)
        }
        do { if let lastCaret { try replacement.updateCaret(lastCaret) } }
        catch { replacement.retire(); throw error }
        replacement.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        replacement.frame = bounds; replacement.keyboardHolder = keyboardHolder
        input.onFailure = nil; input.onPasteReview = nil; input.onRetired = nil; input.onInputWithoutProjection = nil
        input.onPasteAwaitingProjection = nil
        input.onDeferredAllowPaste = nil
        input.onKeyboardDismissed = nil
        input.onComposeCommand = nil
        input.removeFromSuperview(); input = replacement
        bindInput(); insertSubview(replacement, aboveSubview: renderer)
    }
    public func confirmPaste(id: UUID) throws {
        guard !retired else { throw TerminalInputError.unavailable }
        try input.confirmPaste(id: id)
    }
    public func cancelPaste(id: UUID) { input.cancelPaste(id: id) }
    /// Retains no authority to replay input on another transport. The session
    /// owner separately closes its channel and settles admitted input receipts.
    public func retire() {
        guard !retired else { return }
        cancelHardwarePointer()
        clearSelection(); stopMomentum()
        onRemotePointer = nil
        onKeyboardRequest = nil; onDeferredAllowPaste = nil; onFontSizeChange = nil; onFontRevision = nil; onRemoteScroll = nil; onRemoteClick = nil
        onKeyboardDismissed = nil; onComposeCommand = nil; remoteScroll = nil; panAnchor = nil
        onLocalViewportChange = nil; localPan = nil
        sceneActivityGeneration = UUID()
        retired = true; wantsKeyboard = false; sceneActive = false; lastCaret = nil; lastAppearance = nil
        input.canCopySelection = nil; input.copySelection = nil
        input.onFailure = nil; input.onPasteReview = nil; input.onRetired = nil; input.onInputWithoutProjection = nil
        input.onPasteAwaitingProjection = nil
        input.onDeferredAllowPaste = nil
        input.onKeyboardDismissed = nil
        onHistoryViewportRequest = nil; liveButton.isHidden = true
        renderer.onFailure = nil; renderer.onCaret = nil; renderer.onAppearance = nil
        renderer.onCaretUnavailable = nil; renderer.onViewportChange = nil; onViewportChange = nil
        renderer.onProjectionInvalidated = nil; renderer.onLocalViewportChange = nil; renderer.onCursorRevealRequest = nil
        input.retire(); renderer.retire()
    }
}

/// Immediate hardware button recognition: a quick click still emits Down then
/// Up, while trackpad motion emits Move. No timer, task or parallel egress queue.
@MainActor
final class NativeTerminalPointerRecognizer: UIGestureRecognizer {
    var onPointer: (@MainActor (TerminalPointerPhase, TerminalPointerButton, CGPoint, TerminalKeyModifiers) -> Bool)?
    var onCancel: (@MainActor () -> Void)?
    private var tracked: UITouch?
    private var capturedButton: TerminalPointerButton?
    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent) {
        if tracked != nil {
            onCancel?(); tracked = nil; capturedButton = nil; state = .cancelled; return
        }
        guard state == .possible, touches.count == 1, let touch = touches.first,
              touch.type == .indirectPointer, let button = Self.button(event.buttonMask),
              onPointer?(.down, button, touch.location(in: view), Self.modifiers(event.modifierFlags)) == true else {
            state = .failed; return
        }
        tracked = touch; capturedButton = button; state = .began
    }
    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent) {
        guard let tracked, touches.contains(tracked), let button = capturedButton else { return }
        if onPointer?(.move, button, tracked.location(in: view), Self.modifiers(event.modifierFlags)) == true {
            state = .changed
        } else { onCancel?(); self.tracked = nil; capturedButton = nil; state = .cancelled }
    }
    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent) {
        guard let tracked, touches.contains(tracked), let button = capturedButton else { return }
        _ = onPointer?(.up, button, tracked.location(in: view), Self.modifiers(event.modifierFlags))
        self.tracked = nil; capturedButton = nil; state = .ended
    }
    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent) {
        onCancel?(); tracked = nil; capturedButton = nil; state = .cancelled
    }
    override func reset() {
        if tracked != nil { onCancel?() }
        tracked = nil; capturedButton = nil
        super.reset()
    }
    static func button(_ mask: UIEvent.ButtonMask) -> TerminalPointerButton? {
        if mask == .primary { return .left }
        if mask == .secondary { return .right }
        if mask.rawValue == 4 { return .middle }
        return nil // Chorded buttons never steal an existing gesture.
    }
    private static func modifiers(_ flags: UIKeyModifierFlags) -> TerminalKeyModifiers {
        var result: TerminalKeyModifiers = []
        if flags.contains(.shift) { result.insert(.shift) }
        if flags.contains(.control) { result.insert(.control) }
        if flags.contains(.alternate) { result.insert(.alt) }
        if flags.contains(.command) { result.insert(.command) }
        if flags.contains(.alphaShift) { result.insert(.capsLock) }
        return result
    }
}

/// The terminal canvas edit menu: Copy (when text is selected), Paste (when editable
/// with clipboard text, preferring UIKit's system `paste:` command), and Select All.
extension NativeTerminalView: @preconcurrency UIEditMenuInteractionDelegate {
    static func systemPasteCommand(in elements: [UIMenuElement]) -> UICommand? {
        for element in elements {
            if let command = element as? UICommand,
               command.action == #selector(UIResponderStandardEditActions.paste(_:)) {
                return command
            }
            if let menu = element as? UIMenu, let found = systemPasteCommand(in: menu.children) {
                return found
            }
        }
        return nil
    }

    public func editMenuInteraction(_ interaction: UIEditMenuInteraction, menuFor configuration: UIEditMenuConfiguration,
                                    suggestedActions: [UIMenuElement]) -> UIMenu? {
        guard !retired else { return nil }
        var actions: [UIMenuElement] = []
        if selection != nil {
            actions.append(UIAction(title: "Copy", image: UIImage(systemName: "doc.on.doc")) { [weak self] _ in
                self?.copySelection()
            })
        }
        if canOfferPaste {
            if let pasteCommand = Self.systemPasteCommand(in: suggestedActions) {
                actions.append(pasteCommand)
            } else {
                actions.append(UIAction(title: "Paste", image: UIImage(systemName: "doc.on.clipboard")) { [weak self] _ in
                    self?.paste(nil)
                })
            }
        }
        if canSelectScreen {
            actions.append(UIAction(title: "Select All", image: UIImage(systemName: "selection.pin.in.out")) { [weak self] _ in
                self?.selectScreen()
            })
        }
        guard !actions.isEmpty else { return nil }
        return UIMenu(children: actions)
    }

    public func editMenuInteraction(_ interaction: UIEditMenuInteraction,
                                    targetRectFor configuration: UIEditMenuConfiguration) -> CGRect {
        if selection != nil, let selectionBounds = selectionOverlay.selectionBounds {
            let visible = selectionBounds.intersection(bounds)
            if !visible.isNull { return visible }
        }
        if let anchor = editMenuAnchor {
            let rect = CGRect(x: anchor.x, y: anchor.y, width: 1, height: 1).intersection(bounds)
            return rect.isNull ? .null : rect
        }
        return .null
    }

    public func editMenuInteraction(_ interaction: UIEditMenuInteraction,
                                    willDismissMenuFor configuration: UIEditMenuConfiguration,
                                    animator: any UIEditMenuInteractionAnimating) {
        editMenuAnchor = nil
    }
}

/// A selection handle's touches belong to its own drag: a press or tap on a
/// handle neither starts a new selection nor clears the current one.
@MainActor
private final class NativeTerminalTouchFilter: NSObject, UIGestureRecognizerDelegate {
    func gestureRecognizer(_ recognizer: UIGestureRecognizer, shouldReceive touch: UITouch) -> Bool {
        var target = touch.view
        while let view = target {
            // Retry display and other native controls own their taps. A
            // terminal recognizer must not cancel the button or send its touch
            // through to the remote application.
            if view is UIControl || view is NativeTerminalSelectionOverlay.SelectionHandle { return false }
            target = view.superview
        }
        return true
    }
}

/// Only a mostly vertical drag scrolls history; sideways drags stay free.
@MainActor
private final class NativeTerminalHistoryPanDelegate: NSObject, UIGestureRecognizerDelegate {
    var permitsLocalPan: (@MainActor () -> Bool)?
    func gestureRecognizer(_ recognizer: UIGestureRecognizer, shouldReceive touch: UITouch) -> Bool {
        !(touch.view is NativeTerminalSelectionOverlay.SelectionHandle)
    }
    func gestureRecognizerShouldBegin(_ recognizer: UIGestureRecognizer) -> Bool {
        guard let pan = recognizer as? UIPanGestureRecognizer, let view = pan.view else { return false }
        guard !UIAccessibility.isVoiceOverRunning else { return false }
        if permitsLocalPan?() == true { return true }
        let velocity = pan.velocity(in: view)
        return abs(velocity.y) > abs(velocity.x)
    }
}
#endif
#endif
