#if canImport(UIKit)
import UIKit
import XCTest
@testable import FrankenTermKit

private actor UIKitInputTransport: TerminalByteTransport {
    nonisolated let identity: TerminalConnectionIdentity
    private var output = Data()
    init() throws {
        identity = try TerminalConnectionIdentity(workspaceID: "work", machineID: "machine", routeID: "route",
                                                  routeRevision: 1, transportID: UUID(), channelID: UUID())
    }
    func writeSome(_ bytes: Data) async throws -> TerminalTransportWrite { output += bytes; return .accepted(bytes.count) }
    func close() async {}
    func bytes() -> Data { output }
}
private struct UIKitInputEncoder: TerminalKeyboardEncoding {
    var recordsModifiers = false
    var supportsPaste: Bool { true }
    func encode(_ intent: TerminalKeyboardIntent, source: TerminalSource, maximumBytes: Int) async throws -> Data {
        let value: String
        switch intent {
        case .text(let text): value = text
        case .key(let key, .press): value = "<key:\(label(key))>"
        case .key(let key, .down): value = "<down:\(label(key))>"
        case .key(let key, .repeated): value = "<repeat:\(label(key))>"
        case .key(let key, .up): value = "<up:\(label(key))>"
        case .releaseAll: value = ""
        }
        guard value.utf8.count <= maximumBytes else { throw TerminalKeyboardError.capacity }
        return Data(value.utf8)
    }
    private func label(_ key: TerminalHardwareKey) -> String {
        recordsModifiers ? "\(key.usage):\(key.modifiers.rawValue)" : "\(key.usage)"
    }
    func preparePaste(_ text: String, source: TerminalSource, maximumBytes: Int) async throws -> TerminalPreparedPaste {
        guard text.utf8.count <= maximumBytes else { throw TerminalKeyboardError.capacity }
        return TerminalPreparedPaste(text: text, bracketed: true)
    }
}
/// UIKit makes presses only from real hardware; these stand in for one key.
private final class HardwareKey: UIKey {
    private let usage: UIKeyboardHIDUsage
    private let flags: UIKeyModifierFlags
    private let text: String
    init(_ usage: UIKeyboardHIDUsage, modifiers: UIKeyModifierFlags = [], text: String = "") {
        self.usage = usage; flags = modifiers; self.text = text; super.init()
    }
    required init?(coder: NSCoder) { nil }
    override var keyCode: UIKeyboardHIDUsage { usage }
    override var modifierFlags: UIKeyModifierFlags { flags }
    override var characters: String { text }
    override var charactersIgnoringModifiers: String { text }
}
private final class HardwarePress: UIPress {
    private let hardwareKey: UIKey
    @MainActor
    init(_ usage: UIKeyboardHIDUsage, modifiers: UIKeyModifierFlags = [], text: String = "") {
        hardwareKey = HardwareKey(usage, modifiers: modifiers, text: text); super.init()
    }
    override var key: UIKey? { hardwareKey }
}
@MainActor
private final class NativeInputDelegate: NSObject, UITextInputDelegate {
    var calls: [String] = []
    func textWillChange(_ textInput: (any UITextInput)?) { calls.append("textWillChange") }
    func textDidChange(_ textInput: (any UITextInput)?) { calls.append("textDidChange") }
    func selectionWillChange(_ textInput: (any UITextInput)?) { calls.append("selectionWillChange") }
    func selectionDidChange(_ textInput: (any UITextInput)?) { calls.append("selectionDidChange") }
    // Required since iOS 18.4; the terminal input view publishes no conversation context.
    func conversationContext(_ context: UIConversationContext?, didChange textInput: (any UITextInput)?) {
        calls.append("conversationContextDidChange")
    }
}

/// These tests require the real UIKit SDK. Linux deliberately excludes them;
/// portable coordination tests are not a substitute for this native boundary.
@MainActor
final class NativeTerminalInputTests: XCTestCase {
    private func setup(preferences: TerminalHardwarePreferencesStore? = nil, recordsModifiers: Bool = false,
                       pasteboard: UIPasteboard? = nil, hasCaret: Bool = true,
                       pasteProjectionWait: Duration = .seconds(5)) async throws
        -> (TerminalInputCoordinator, UIKitInputTransport, TerminalSource, NativeTerminalInputView) {
        let coordinator = try TerminalInputCoordinator()
        let transport = try UIKitInputTransport()
        let source = try await coordinator.attach(transport)
        let stream = try await coordinator.makeStream(sceneID: UUID())
        let focus = try await coordinator.changeFocus(stream, to: source)
        let session = try TerminalKeyboardSession(focus: focus, coordinator: coordinator,
            encoder: UIKitInputEncoder(recordsModifiers: recordsModifiers))
        let store: TerminalHardwarePreferencesStore
        if let preferences { store = preferences }
        else {
            store = TerminalHardwarePreferencesStore(
                defaults: try XCTUnwrap(UserDefaults(suiteName: "NativeTerminalInputTests.\(UUID())")))
        }
        let view = try NativeTerminalInputView(session: session, hardwarePreferences: store,
                                              pasteboard: pasteboard, pasteProjectionWait: pasteProjectionWait)
        view.frame = CGRect(x: 0, y: 0, width: 320, height: 480)
        if hasCaret {
            try view.updateCaret(NativeTerminalCaret(source: source, revision: 1, rect: CGRect(x: 20, y: 20, width: 2, height: 20)))
        }
        return (coordinator, transport, source, view)
    }
    private func drain(_ coordinator: TerminalInputCoordinator, _ source: TerminalSource) async throws {
        for _ in 0..<10_000 {
            if try await coordinator.drainOne(source) == .idle { return }
        }
        XCTFail("native test transport failed to drain within its bound")
    }
    /// A key-row button by its accessibility label.
    private func accessoryButton(_ view: NativeTerminalInputView, _ label: String) -> UIButton? {
        func find(_ root: UIView) -> UIButton? {
            if let button = root as? UIButton, button.accessibilityLabel == label { return button }
            return root.subviews.lazy.compactMap(find).first
        }
        return view.inputAccessoryView.flatMap(find)
    }
    func testRealUITextInputCompositionSendsOnlyFinalCandidateOnce() async throws {
        let (coordinator, transport, source, view) = try await setup()
        view.setMarkedText("ni", selectedRange: NSRange(location: 2, length: 0))
        view.setMarkedText("你", selectedRange: NSRange(location: 1, length: 0))
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let before = await transport.bytes(); XCTAssertTrue(before.isEmpty)
        view.unmarkText(); view.unmarkText()
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let after = await transport.bytes(); XCTAssertEqual(after, Data("你".utf8))
        XCTAssertNil(view.markedTextRange)
        view.retire(); await view.session.waitUntilSuspended()
    }
    func testSoftwareReturnAndTabUseCanonicalKeysOutsideComposition() async throws {
        let (coordinator, transport, source, view) = try await setup()
        view.insertText("hello"); view.insertText("\n"); view.insertText("\t")
        view.setMarkedText("candidate", selectedRange: NSRange(location: 9, length: 0))
        view.insertText("final")
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let output = await transport.bytes(); XCTAssertEqual(output, Data("hello<key:40><key:43>final".utf8))
        view.retire(); await view.session.waitUntilSuspended()
    }
    func testUTF16RangesRejectSurrogateHalvesAndForeignResponderPositions() async throws {
        let (_, _, _, view) = try await setup()
        let (_, _, _, other) = try await setup()
        view.setMarkedText("🦀e\u{301}", selectedRange: NSRange(location: 4, length: 0))
        XCTAssertNil(view.position(from: view.beginningOfDocument, offset: 1))
        XCTAssertNil(view.position(from: view.endOfDocument, offset: Int.max))
        let middle = try XCTUnwrap(view.position(from: view.beginningOfDocument, offset: 2))
        let first = try XCTUnwrap(view.textRange(from: view.beginningOfDocument, to: middle))
        XCTAssertEqual(view.text(in: first), "🦀")
        XCTAssertNil(other.text(in: first))
        XCTAssertNil(other.textRange(from: view.beginningOfDocument, to: other.endOfDocument))
        view.deleteBackward(); XCTAssertEqual(view.session.document.text, "🦀")
        view.deleteBackward(); XCTAssertEqual(view.session.document.text, "")
        XCTAssertNotNil(view.markedTextRange)
        view.retire(); other.retire()
        await view.session.waitUntilSuspended(); await other.session.waitUntilSuspended()
    }
    func testSourceAndRevisionBoundCaretRejectsStaleLayout() async throws {
        let (_, _, source, view) = try await setup()
        let (_, _, foreign, other) = try await setup()
        let rect = CGRect(x: 40, y: 50, width: 2, height: 20)
        try view.updateCaret(NativeTerminalCaret(source: source, revision: 2, rect: rect))
        try view.updateCaret(NativeTerminalCaret(source: source, revision: 2, rect: rect))
        XCTAssertEqual(view.caretRect(for: view.beginningOfDocument), rect)
        XCTAssertThrowsError(try view.updateCaret(NativeTerminalCaret(source: source, revision: 2,
            rect: rect.offsetBy(dx: 10, dy: 0))))
        XCTAssertThrowsError(try view.updateCaret(NativeTerminalCaret(source: source, revision: 1, rect: .zero)))
        XCTAssertThrowsError(try view.updateCaret(NativeTerminalCaret(source: foreign, revision: 3, rect: rect)))
        XCTAssertThrowsError(try view.updateCaret(NativeTerminalCaret(source: source, revision: 3,
            rect: CGRect(x: CGFloat.nan, y: 0, width: 2, height: 20))))
        view.retire(); other.retire()
        await view.session.waitUntilSuspended(); await other.session.waitUntilSuspended()
    }
    func testInvalidatedGeometryPreservesCompositionAndRequiresANewerMatchingProjection() async throws {
        let (coordinator, transport, source, view) = try await setup()
        let (_, _, foreign, other) = try await setup()
        let rendered = CGRect(x: 40, y: 50, width: 2, height: 20)
        try view.updateCaret(NativeTerminalCaret(source: source, revision: 4, rect: rendered))
        let candidate = "🦀e\u{301}"
        view.setMarkedText(candidate, selectedRange: NSRange(location: 4, length: 0))
        await view.session.waitUntilSettled()
        let range = try XCTUnwrap(view.textRange(from: view.beginningOfDocument, to: view.endOfDocument))
        let delegate = NativeInputDelegate(); view.inputDelegate = delegate

        XCTAssertThrowsError(try view.invalidateRenderedCaret(source: foreign))
        XCTAssertTrue(view.isEditable); XCTAssertTrue(view.canBecomeFirstResponder)
        try view.invalidateRenderedCaret(source: source)
        try view.invalidateRenderedCaret(source: source)
        XCTAssertEqual(delegate.calls, ["selectionWillChange", "selectionDidChange"])
        XCTAssertFalse(view.isEditable); XCTAssertFalse(view.canBecomeFirstResponder)
        XCTAssertTrue(view.session.acceptsInput, "temporary projection loss does not retire the focus")
        XCTAssertTrue(view.session.document.isMarked); XCTAssertEqual(view.session.document.text, candidate)
        XCTAssertNotNil(view.markedTextRange)
        XCTAssertEqual(view.caretRect(for: view.beginningOfDocument), .zero)
        XCTAssertEqual(view.firstRect(for: range), .zero)
        XCTAssertTrue(view.selectionRects(for: range).isEmpty)
        XCTAssertNil(view.closestPosition(to: CGPoint(x: 40, y: 50)))

        // These may be delayed UIKit callbacks from the now-invalid projection.
        // None may commit, replace, delete, select, or discard the pending IME candidate.
        view.unmarkText(); view.insertText("late"); view.deleteBackward()
        view.replace(range, withText: "replacement")
        view.setMarkedText("late candidate", selectedRange: NSRange(location: 0, length: 0))
        view.selectedTextRange = range
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let before = await transport.bytes(); XCTAssertTrue(before.isEmpty)
        XCTAssertEqual(view.session.document.text, candidate)
        XCTAssertEqual(view.session.document.selection, NSRange(location: 4, length: 0))
        XCTAssertEqual(delegate.calls, ["selectionWillChange", "selectionDidChange"])

        for revision: UInt64 in [1, 4] {
            XCTAssertThrowsError(try view.updateCaret(NativeTerminalCaret(source: source, revision: revision,
                                                                          rect: rendered))) {
                XCTAssertEqual($0 as? TerminalInputError, .stale)
            }
        }
        XCTAssertThrowsError(try view.updateCaret(NativeTerminalCaret(source: foreign, revision: 5, rect: rendered)))
        XCTAssertFalse(view.isEditable); XCTAssertEqual(view.caretRect(for: view.beginningOfDocument), .zero)
        try view.updateCaret(NativeTerminalCaret(source: source, revision: 5, rect: rendered.offsetBy(dx: 10, dy: 0)))
        XCTAssertTrue(view.isEditable); XCTAssertTrue(view.canBecomeFirstResponder)
        XCTAssertEqual(view.session.document.text, candidate)
        XCTAssertGreaterThan(view.caretRect(for: view.beginningOfDocument).height, 0)
        view.unmarkText(); view.unmarkText()
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let after = await transport.bytes(); XCTAssertEqual(after, Data(candidate.utf8))
        XCTAssertNil(view.markedTextRange)
        view.retire(); other.retire()
        await view.session.waitUntilSuspended(); await other.session.waitUntilSuspended()
    }
    /// A resize or new text size redraws the live screen: keys typed meanwhile
    /// still reach the shell, and so does what an input method commits. With
    /// history shown nothing is sent, composition included.
    func testTypingWhileTheLiveScreenIsRedrawnIsSent() async throws {
        let (coordinator, transport, source, view) = try await setup()
        view.onInputWithoutProjection = { true }
        try view.updateCaret(NativeTerminalCaret(source: source, revision: 2,
                                                  rect: CGRect(x: 30, y: 40, width: 2, height: 20)))
        try view.invalidateRenderedCaret(source: source)
        XCTAssertFalse(view.isEditable)
        view.insertText("lsx"); view.deleteBackward(); view.insertText("\n")
        // The key row's keys are keys too.
        try XCTUnwrap(accessoryButton(view, "Arrow pad")).sendActions(for: .touchUpInside)
        let left = try XCTUnwrap(accessoryButton(view, "Left arrow"))
        XCTAssertTrue(left.isEnabled, "the key row stays usable while the screen is redrawn")
        left.sendActions(for: .touchUpInside)
        // A conversion the input method commits with its own text, then a
        // candidate committed as it stands; only the committed text is sent.
        view.setMarkedText("か", selectedRange: NSRange(location: 1, length: 0))
        view.setMarkedText("かん", selectedRange: NSRange(location: 2, length: 0))
        XCTAssertTrue(view.session.document.isMarked, "the candidate is kept while the caret is redrawn")
        view.insertText("漢")
        view.setMarkedText("ü", selectedRange: NSRange(location: 1, length: 0))
        view.unmarkText()
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let sent = await transport.bytes()
        XCTAssertEqual(String(decoding: sent, as: UTF8.self), "lsx<key:42><key:40><key:80>漢ü")
        XCTAssertFalse(view.session.document.isMarked)

        view.onInputWithoutProjection = { false }
        view.insertText("pwd\n"); left.sendActions(for: .touchUpInside)
        view.setMarkedText("ä", selectedRange: NSRange(location: 1, length: 0)); view.unmarkText()
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let after = await transport.bytes()
        XCTAssertEqual(after, sent, "with history shown, typing is not sent")
        XCTAssertFalse(view.session.document.isMarked, "nor is a candidate kept")
        view.retire()
        await view.session.waitUntilSuspended()
    }
    func testInvalidatedGeometryRevokesPasteReviewAndBlocksOutgoingInputUntilRestored() async throws {
        let (coordinator, transport, source, view) = try await setup()
        var offered: [TerminalPasteReview] = []
        view.onPasteReview = { offered.append($0) }
        view.requestPasteReview(text: "echo before")
        let oldReview = try XCTUnwrap(offered.first)
        XCTAssertNotNil(view.pendingPaste)
        try view.invalidateRenderedCaret(source: source)
        XCTAssertNil(view.pendingPaste)
        XCTAssertFalse(view.canPerformAction(#selector(NativeTerminalInputView.paste(_:)), withSender: nil))
        XCTAssertThrowsError(try view.confirmPaste(id: oldReview.id))
        view.requestPasteReview(text: "blocked")
        view.paste(nil) // The geometry guard must return before accessing the clipboard.
        view.insertText("blocked"); view.insertText("\n"); view.deleteBackward()
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let before = await transport.bytes(); XCTAssertTrue(before.isEmpty)
        XCTAssertEqual(offered.count, 1); XCTAssertNil(view.pendingPaste)

        try view.updateCaret(NativeTerminalCaret(source: source, revision: 2,
                                                  rect: CGRect(x: 30, y: 40, width: 2, height: 20)))
        XCTAssertTrue(view.isEditable)
        XCTAssertThrowsError(try view.confirmPaste(id: oldReview.id), "restoring geometry does not revive a cancelled review")
        view.requestPasteReview(text: "echo after\npwd")
        XCTAssertEqual(offered.count, 2)
        let freshReview = try XCTUnwrap(offered.last)
        XCTAssertNotEqual(freshReview.id, oldReview.id)
        try view.confirmPaste(id: freshReview.id)
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let after = await transport.bytes()
        XCTAssertEqual(after, Data("\u{1B}[200~echo after\npwd\u{1B}[201~".utf8))
        view.retire(); await view.session.waitUntilSuspended()
    }
    func testRetirementNotifiesDelegateAndLateUIKitCallbacksCannotCommit() async throws {
        let (coordinator, transport, source, view) = try await setup()
        let delegate = NativeInputDelegate(); view.inputDelegate = delegate
        view.setMarkedText("private draft", selectedRange: NSRange(location: 13, length: 0))
        XCTAssertTrue(delegate.calls.isEmpty, "UIKit-initiated mutations must not recurse through its delegate")
        view.retire(); view.unmarkText(); view.insertText("late"); view.deleteBackward()
        await view.session.waitUntilSuspended(); try await drain(coordinator, source)
        let output = await transport.bytes(); XCTAssertTrue(output.isEmpty)
        XCTAssertEqual(delegate.calls, ["textWillChange", "selectionWillChange", "selectionDidChange", "textDidChange"])
        XCTAssertFalse(view.canBecomeFirstResponder)
        XCTAssertFalse(view.hasText)
    }
    func testIntentionalKeyboardHideSealsCompositionBeforeOneReactivationRequest() async throws {
        let (coordinator, transport, source, view) = try await setup()
        let (window, holder) = try keyboardWindow(view)
        defer { window.isHidden = true }
        var events: [String] = []
        view.onRetired = { events.append("retired") }
        view.onKeyboardDismissed = {
            XCTAssertFalse(view.session.acceptsInput)
            XCTAssertFalse(view.isFirstResponder)
            events.append("dismissed")
        }
        view.setMarkedText("private draft", selectedRange: NSRange(location: 13, length: 0))
        let hide = try XCTUnwrap(accessoryButton(view, "Hide keyboard"))
        hide.sendActions(for: .touchUpInside)
        view.hideKeyboard(); view.unmarkText(); view.insertText("late")
        await view.session.waitUntilSuspended(); try await drain(coordinator, source)
        XCTAssertEqual(events, ["retired", "dismissed"], "one intentional action requests one fresh focus")
        XCTAssertFalse(holder.isHolding, "hiding the keyboard is not a handoff to the keyboard holder")
        let output = await transport.bytes()
        XCTAssertTrue(output.isEmpty, "hiding does not commit IME text or admit a late responder callback")
    }
    func testOrdinaryResponderRetirementNeverRequestsHiddenKeyboardReactivation() async throws {
        let (_, _, _, view) = try await setup()
        var requests = 0
        view.onKeyboardDismissed = { requests += 1 }
        view.retire(); view.hideKeyboard(); view.requestKeyboard(false)
        await view.session.waitUntilSuspended()
        XCTAssertEqual(requests, 0)
        XCTAssertFalse(view.canBecomeFirstResponder)
        XCTAssertFalse(view.session.acceptsInput)
    }
    func testPasteNeedsSourceBoundConfirmationAndDoesNotAppendReturn() async throws {
        let (coordinator, transport, source, view) = try await setup()
        var offered: TerminalPasteReview?
        view.onPasteReview = { offered = $0 }
        view.requestPasteReview(text: "echo one\necho two")
        let review = try XCTUnwrap(offered)
        XCTAssertEqual(review.focus, view.session.originalFocus)
        XCTAssertEqual(view.session.accounting.pendingEvents, 0)
        XCTAssertThrowsError(try view.confirmPaste(id: UUID()))
        try view.confirmPaste(id: review.id)
        XCTAssertThrowsError(try view.confirmPaste(id: review.id))
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let output = await transport.bytes()
        XCTAssertEqual(output, Data("\u{1B}[200~echo one\necho two\u{1B}[201~".utf8))
        view.retire(); await view.session.waitUntilSuspended()
    }
    func testPreparingAndShowingReviewBlockOrdinaryInputButKeepExplicitPasteFocus() async throws {
        let (coordinator, transport, source, view) = try await setup()
        let focus = view.session.originalFocus
        var offered: TerminalPasteReview?
        view.onPasteReview = { offered = $0 }
        // The session installs this hold before requesting the replacement
        // native responder, even before the draft has offered a paste candidate.
        view.setReviewingPaste(true)
        XCTAssertFalse(view.isEditable)
        XCTAssertTrue(view.canReviewPaste)
        XCTAssertTrue(view.canBecomeFirstResponder)
        view.insertText("\n"); view.insertText("\t"); view.insertText("hidden command")
        view.deleteBackward()
        view.setMarkedText("候補", selectedRange: NSRange(location: 2, length: 0)); view.unmarkText()
        XCTAssertFalse(view.session.document.isMarked)
        XCTAssertEqual(view.session.accounting.pendingEvents, 0)
        view.requestPasteReview(text: "reviewed\ntext")
        let review = try XCTUnwrap(offered)
        XCTAssertEqual(review.focus, focus)
        view.insertText("\n"); view.insertText("hidden suffix"); view.deleteBackward()
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let before = await transport.bytes(); XCTAssertTrue(before.isEmpty)
        try view.confirmPaste(id: review.id)
        view.insertText("\n")
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let confirmed = await transport.bytes()
        XCTAssertEqual(confirmed, Data("\u{1B}[200~reviewed\ntext\u{1B}[201~".utf8))
        XCTAssertFalse(view.isEditable, "panel ownership outlives the consumed candidate")
        view.setReviewingPaste(false)
        XCTAssertTrue(view.isEditable)
        XCTAssertEqual(view.session.originalFocus, focus)
        view.insertText("visible")
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let after = await transport.bytes()
        XCTAssertEqual(after, confirmed + Data("visible".utf8))
        view.retire(); await view.session.waitUntilSuspended()
    }
    func testPendingReviewBlocksInputUntilCancellationAndCannotSurviveRetirement() async throws {
        let (coordinator, transport, source, view) = try await setup()
        try XCTUnwrap(accessoryButton(view, "Arrow pad")).sendActions(for: .touchUpInside)
        let left = try XCTUnwrap(accessoryButton(view, "Left arrow"))
        left.sendActions(for: .touchDown)
        view.onPasteReview = { _ in }
        view.requestPasteReview(text: "unconfirmed")
        let review = try XCTUnwrap(view.pendingPaste)
        // Even an adapter that has not installed a separate panel hold cannot
        // expose the hidden shell while its native candidate is pending.
        view.setReviewingPaste(false)
        XCTAssertFalse(view.isEditable)
        view.insertText("\n"); view.deleteBackward()
        view.cancelPaste(id: review.id)
        XCTAssertTrue(view.isEditable)
        left.sendActions(for: .touchUpInside) // Lifting after cancellation must not move the cursor.
        XCTAssertThrowsError(try view.confirmPaste(id: review.id))
        view.setReviewingPaste(true)
        view.requestPasteReview(text: "also unconfirmed")
        let retiredReview = try XCTUnwrap(view.pendingPaste)
        view.retire(); view.setReviewingPaste(false)
        XCTAssertFalse(view.isEditable)
        XCTAssertFalse(view.canReviewPaste)
        XCTAssertThrowsError(try view.confirmPaste(id: retiredReview.id))
        await view.session.waitUntilSuspended(); try await drain(coordinator, source)
        let output = await transport.bytes(); XCTAssertTrue(output.isEmpty)
    }
    func testUnsafePasteIsRejectedWithoutCreatingAReview() async throws {
        let (_, _, _, view) = try await setup()
        var reviews = 0, failures = 0
        view.onPasteReview = { _ in reviews += 1 }
        view.onFailure = { _ in failures += 1 }
        view.requestPasteReview(text: "\u{1B}[201~execute\n")
        view.requestPasteReview(text: String(repeating: "x", count: 32_769))
        XCTAssertEqual(reviews, 0); XCTAssertEqual(failures, 2); XCTAssertNil(view.pendingPaste)
        view.retire(); await view.session.waitUntilSuspended()
    }

    func testEditMenuPastesAllTextItemsOnceAndRejectsMixedOrUnsafeInput() async throws {
        let pasteboard = UIPasteboard.withUniqueName()
        let (coordinator, transport, source, view) = try await setup(pasteboard: pasteboard)
        var offered: [TerminalPasteReview] = []
        view.onPasteReview = { offered.append($0) }
        pasteboard.setItems([["public.utf8-plain-text": "partial"], ["public.data": Data([0])]])
        view.paste(nil)
        pasteboard.strings = ["partial", "\u{1B}"]
        view.paste(nil)
        XCTAssertTrue(offered.isEmpty)
        XCTAssertNil(view.pendingPaste)

        pasteboard.strings = ["one", "界", ""]
        XCTAssertTrue(view.canPerformAction(#selector(NativeTerminalInputView.paste(_:)), withSender: nil))
        view.paste(nil)
        XCTAssertEqual(offered.map(\.text), ["one\n界"])
        let review = try XCTUnwrap(offered.first)
        try view.confirmPaste(id: review.id)
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let sent = await transport.bytes()
        XCTAssertEqual(sent, Data("\u{1B}[200~one\n界\u{1B}[201~".utf8))
        view.retire(); await view.session.waitUntilSuspended()
    }

    func testEditMenuPasteDuringRedrawCapturesOnceAndWaitsForTheSameCaret() async throws {
        let pasteboard = UIPasteboard.withUniqueName()
        pasteboard.string = "echo one\necho two"
        let (coordinator, transport, source, view) = try await setup(pasteboard: pasteboard)
        let foreign = try await coordinator.attach(UIKitInputTransport())
        var offered: [TerminalPasteReview] = []
        view.onPasteReview = { offered.append($0) }
        view.onPasteAwaitingProjection = { true }
        try view.invalidateRenderedCaret(source: source)
        XCTAssertFalse(view.canReviewPaste)
        XCTAssertTrue(view.canPerformAction(#selector(NativeTerminalInputView.paste(_:)), withSender: nil))

        view.paste(nil)
        pasteboard.string = "a later clipboard value"
        view.paste(nil)
        view.requestPaste(text: "another tap cannot replace the first paste")
        view.insertText("\n")
        XCTAssertFalse(view.canRequestPaste, "one retained value bounds repeated paste actions")
        XCTAssertTrue(offered.isEmpty)
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let before = await transport.bytes(); XCTAssertTrue(before.isEmpty)

        XCTAssertThrowsError(try view.updateCaret(.init(source: source, revision: 1,
                                                       rect: CGRect(x: 20, y: 20, width: 2, height: 20))))
        XCTAssertThrowsError(try view.updateCaret(.init(source: foreign, revision: 2,
                                                       rect: CGRect(x: 20, y: 20, width: 2, height: 20))))
        XCTAssertTrue(offered.isEmpty, "an invalidated caret cannot authorize the paste")
        try view.updateCaret(.init(source: source, revision: 2,
                                   rect: CGRect(x: 30, y: 40, width: 2, height: 20)))
        let review = try XCTUnwrap(offered.first)
        XCTAssertEqual(review.text, "echo one\necho two", "the clipboard is not reread after waiting")
        XCTAssertEqual(review.focus, view.session.originalFocus)
        XCTAssertEqual(review.keyboardID, view.session.id)
        try view.confirmPaste(id: review.id)
        try view.updateCaret(.init(source: source, revision: 2,
                                   rect: CGRect(x: 30, y: 40, width: 2, height: 20)))
        XCTAssertEqual(offered.count, 1)
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let sent = await transport.bytes()
        XCTAssertEqual(sent, Data("\u{1B}[200~echo one\necho two\u{1B}[201~".utf8),
                       "one exact paste, with no later Return overtaking it and no added Return")
        view.retire(); await view.session.waitUntilSuspended()
    }

    func testDeferredPasteDoesNotBypassFirstFrameOrRetainUnsafeText() async throws {
        let (_, _, source, view) = try await setup(hasCaret: false)
        var offered = 0, failures = 0
        view.onPasteReview = { _ in offered += 1 }
        view.onFailure = { _ in failures += 1 }
        view.onPasteAwaitingProjection = { true }
        XCTAssertFalse(view.canRequestPaste, "a redraw allowance is not first-frame authority")
        view.requestPaste(text: "before the first frame")
        try view.updateCaret(.init(source: source, revision: 1,
                                   rect: CGRect(x: 20, y: 20, width: 2, height: 20)))
        XCTAssertEqual(offered, 0)

        try view.invalidateRenderedCaret(source: source)
        view.requestPaste(text: "\u{1B}[201~execute\n")
        view.requestPaste(text: String(repeating: "x", count: 32_769))
        XCTAssertTrue(view.canRequestPaste, "rejected text occupies no deferred slot")
        try view.updateCaret(.init(source: source, revision: 2,
                                   rect: CGRect(x: 20, y: 20, width: 2, height: 20)))
        XCTAssertEqual(failures, 3)
        XCTAssertEqual(offered, 0)
        XCTAssertNil(view.pendingPaste)
        view.retire(); await view.session.waitUntilSuspended()
    }

    func testDeferredPasteIsDiscardedWhenTheViewLeavesLiveOutput() async throws {
        let (coordinator, transport, source, view) = try await setup()
        var offered = 0
        view.onPasteAwaitingProjection = { true }
        view.onPasteReview = { _ in offered += 1 }
        try view.invalidateRenderedCaret(source: source)
        view.requestPaste(text: "must not follow a history visit")
        view.onPasteAwaitingProjection = { false }
        try view.invalidateRenderedCaret(source: source)
        view.onPasteAwaitingProjection = { true }
        try view.updateCaret(.init(source: source, revision: 2,
                                   rect: CGRect(x: 20, y: 20, width: 2, height: 20)))
        XCTAssertEqual(offered, 0)
        XCTAssertNil(view.pendingPaste)
        XCTAssertTrue(view.canRequestPaste)
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let sent = await transport.bytes(); XCTAssertTrue(sent.isEmpty)
        view.retire(); await view.session.waitUntilSuspended()
    }

    func testDeferredPasteCannotFollowFocusToAnotherKeyboardOrTransport() async throws {
        for changesTransport in [false, true] {
            let (coordinator, transport, source, view) = try await setup()
            let otherTransport = try UIKitInputTransport()
            let destination: TerminalSource
            if changesTransport { destination = try await coordinator.attach(otherTransport) }
            else { destination = source }
            var offered = 0
            view.onPasteAwaitingProjection = { true }
            view.onPasteReview = { _ in offered += 1 }
            try view.invalidateRenderedCaret(source: source)
            view.requestPaste(text: "belongs only to the old keyboard")
            let focus = try await view.session.handoff(to: destination)
            let session = try TerminalKeyboardSession(focus: focus, coordinator: coordinator, encoder: UIKitInputEncoder())
            let replacement = try NativeTerminalInputView(session: session)
            replacement.onPasteReview = { _ in offered += 1 }
            try replacement.updateCaret(.init(source: destination, revision: 1,
                                               rect: CGRect(x: 20, y: 20, width: 2, height: 20)))
            try view.updateCaret(.init(source: source, revision: 2,
                                       rect: CGRect(x: 20, y: 20, width: 2, height: 20)))
            XCTAssertEqual(offered, 0)
            XCTAssertNil(view.pendingPaste); XCTAssertNil(replacement.pendingPaste)
            try await drain(coordinator, source)
            if changesTransport { try await drain(coordinator, destination) }
            let originalBytes = await transport.bytes(), replacementBytes = await otherTransport.bytes()
            XCTAssertTrue(originalBytes.isEmpty); XCTAssertTrue(replacementBytes.isEmpty)
            replacement.retire(); await session.waitUntilSuspended()
        }
    }

    func testDeferredPasteExpiresWithoutSendingAndAllowsAFreshUserRequest() async throws {
        let (coordinator, transport, source, view) = try await setup(pasteProjectionWait: .milliseconds(5))
        var offered: [TerminalPasteReview] = [], failures = 0
        view.onPasteAwaitingProjection = { true }
        view.onPasteReview = { offered.append($0) }
        view.onFailure = {
            XCTAssertEqual($0 as? TerminalKeyboardError, .unavailable, "a local wait never reports a transport failure")
            failures += 1
        }
        try view.invalidateRenderedCaret(source: source)
        view.requestPaste(text: "expired")
        for _ in 0..<100 where failures == 0 { try await Task.sleep(for: .milliseconds(10)) }
        XCTAssertEqual(failures, 1)
        XCTAssertTrue(view.canRequestPaste)
        try view.updateCaret(.init(source: source, revision: 2,
                                   rect: CGRect(x: 20, y: 20, width: 2, height: 20)))
        XCTAssertTrue(offered.isEmpty, "a later frame never revives an expired request")
        view.requestPaste(text: "fresh")
        let review = try XCTUnwrap(offered.first)
        try view.confirmPaste(id: review.id)
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        let sent = await transport.bytes()
        XCTAssertEqual(sent, Data("\u{1B}[200~fresh\u{1B}[201~".utf8))
        view.retire(); await view.session.waitUntilSuspended()
    }

    func testApplicationDeactivationDiscardsDeferredPasteBeforeTheNextCaret() async throws {
        let (coordinator, transport, source, view) = try await setup()
        var offered = 0
        view.onPasteAwaitingProjection = { true }
        view.onPasteReview = { _ in offered += 1 }
        try view.invalidateRenderedCaret(source: source)
        view.requestPaste(text: "do not send after backgrounding")
        NotificationCenter.default.post(name: UIApplication.willResignActiveNotification, object: nil)
        await view.session.waitUntilSuspended()
        try view.updateCaret(.init(source: source, revision: 2,
                                   rect: CGRect(x: 20, y: 20, width: 2, height: 20)))
        XCTAssertEqual(offered, 0)
        XCTAssertFalse(view.canRequestPaste)
        try await drain(coordinator, source)
        let sent = await transport.bytes(); XCTAssertTrue(sent.isEmpty)
    }

    /// One window holding the terminal that has the keyboard and a holder.
    private func keyboardWindow(_ view: NativeTerminalInputView,
                                deadline: Duration = .seconds(5)) throws -> (UIWindow, TerminalKeyboardHolder) {
        #if SWIFT_PACKAGE
        // Unhosted package tests have no UIApplication or window scene.
        let window = UIWindow(frame: .zero)
        #else
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        let scene = try XCTUnwrap(scenes.first { $0.activationState == .foregroundActive })
        let window = UIWindow(windowScene: scene)
        #endif
        window.frame = CGRect(x: 0, y: 0, width: 320, height: 480)
        window.rootViewController = UIViewController()
        window.makeKeyAndVisible()
        let holder = TerminalKeyboardHolder(deadline: deadline)
        window.addSubview(holder); window.addSubview(view)
        view.keyboardHolder = holder
        XCTAssertTrue(view.becomeFirstResponder())
        return (window, holder)
    }

    func testAHandoffKeepsTheKeyboardUpUntilTheNextTerminalTakesIt() async throws {
        let (coordinator, transport, source, first) = try await setup()
        let (window, holder) = try keyboardWindow(first)
        defer { window.isHidden = true }
        let between = try await first.session.handoff(to: nil)
        XCTAssertTrue(holder.isHolding, "between terminals the keyboard stays up")
        XCTAssertFalse(first.isFirstResponder)
        holder.insertText("x"); holder.deleteBackward()
        holder.setMarkedText("か", selectedRange: NSRange(location: 1, length: 0))
        XCTAssertEqual(holder.text, "", "the holder keeps no keys, composed or not")
        XCTAssertNil(holder.markedTextRange)

        let focus = try await coordinator.changeFocus(between, to: source)
        let session = try TerminalKeyboardSession(focus: focus, coordinator: coordinator, encoder: UIKitInputEncoder())
        let second = try NativeTerminalInputView(session: session)
        second.frame = window.bounds
        try second.updateCaret(NativeTerminalCaret(source: source, revision: 1, rect: CGRect(x: 20, y: 20, width: 2, height: 20)))
        window.addSubview(second)
        XCTAssertTrue(second.becomeFirstResponder())
        XCTAssertFalse(holder.isHolding, "the next terminal took the keyboard")
        XCTAssertFalse(holder.canBecomeFirstResponder)
        second.insertText("y")
        await session.waitUntilSettled(); try await drain(coordinator, source)
        let sent = await transport.bytes()
        XCTAssertEqual(sent, Data("y".utf8), "keys typed into the holder reach no terminal")
        second.retire(); await session.waitUntilSuspended()
    }

    func testASuspendedTerminalLetsTheKeyboardGoAndAnUnclaimedHoldEnds() async throws {
        let (_, _, _, first) = try await setup()
        let (window, holder) = try keyboardWindow(first)
        defer { window.isHidden = true }
        first.session.suspend()
        await first.session.waitUntilSuspended()
        XCTAssertFalse(holder.isHolding, "a suspension is not a handoff: the keyboard goes down")
        XCTAssertFalse(first.isFirstResponder)

        let (_, _, _, other) = try await setup()
        let (otherWindow, shortHolder) = try keyboardWindow(other, deadline: .milliseconds(100))
        defer { otherWindow.isHidden = true }
        _ = try await other.session.handoff(to: nil)
        XCTAssertTrue(shortHolder.isHolding)
        for _ in 0..<100 where shortHolder.isHolding { try await Task.sleep(for: .milliseconds(20)) }
        XCTAssertFalse(shortHolder.isHolding, "no terminal took it: the keyboard goes down at the deadline")
        XCTAssertFalse(shortHolder.isFirstResponder)
    }

    private func sent(_ view: NativeTerminalInputView, _ coordinator: TerminalInputCoordinator,
                      _ source: TerminalSource, _ transport: UIKitInputTransport) async throws -> String {
        await view.session.waitUntilSettled(); try await drain(coordinator, source)
        return String(decoding: await transport.bytes(), as: UTF8.self)
    }
    private func count(_ text: String, _ token: String) -> Int { text.components(separatedBy: token).count - 1 }

    /// UIKit reports a held hardware key once. A held Backspace or arrow
    /// repeats after a pause, steadily, until it is let go.
    func testAHeldTerminalKeyRepeatsUntilItIsLetGo() async throws {
        let (coordinator, transport, source, view) = try await setup()
        view.keyRepeat = (delay: 0.3, interval: 0.03)
        let backspace = HardwarePress(.keyboardDeleteOrBackspace)
        view.pressesBegan([backspace], with: nil)
        let early = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(early, "<down:42>", "no repeat before the pause")
        try await Task.sleep(for: .milliseconds(600))
        view.pressesEnded([backspace], with: nil)
        let held = try await sent(view, coordinator, source, transport)
        XCTAssertGreaterThanOrEqual(count(held, "<repeat:42>"), 3, held)
        XCTAssertTrue(held.hasPrefix("<down:42><repeat:42>"), held)
        XCTAssertTrue(held.hasSuffix("<repeat:42><up:42>"), held)
        try await Task.sleep(for: .milliseconds(200))
        let after = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(after, held, "a key let go repeats no more")
        view.retire(); await view.session.waitUntilSuspended()
    }

    func testPasteReviewStopsHardwareRepeatUntilReleaseAndANewPress() async throws {
        let (coordinator, transport, source, view) = try await setup()
        let delete = HardwarePress(.keyboardDeleteOrBackspace), enter = HardwarePress(.keyboardReturnOrEnter)
        view.keyRepeat = (delay: 0.05, interval: 0.03)
        view.pressesBegan([delete], with: nil)
        view.setReviewingPaste(true)
        view.pressesBegan([enter], with: nil)
        view.setReviewingPaste(false)
        try await Task.sleep(for: .milliseconds(200))
        view.pressesBegan([delete, enter], with: nil) // UIKit repeats after the timer stopped.
        view.pressesEnded([delete], with: nil); view.pressesCancelled([enter], with: nil)
        view.pressesBegan([enter], with: nil); view.pressesEnded([enter], with: nil)
        let output = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(output, "<down:42><up:42><down:40><up:40>")
        view.retire(); await view.session.waitUntilSuspended()
    }
    func testCompositionDisarmsHeldKeyUntilItsRelease() async throws {
        let (coordinator, transport, source, view) = try await setup()
        view.onFailure = { XCTFail("Unexpected key during composition: \($0)") }
        let left = HardwarePress(.keyboardLeftArrow)
        view.keyRepeat = (delay: 0.05, interval: 0.03)
        view.pressesBegan([left], with: nil)
        view.setMarkedText("か", selectedRange: NSRange(location: 1, length: 0))
        await view.session.waitUntilSettled(); try await Task.sleep(for: .milliseconds(200))
        view.insertText("蚊"); view.pressesEnded([left], with: nil)
        let output = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(output, "<down:80>蚊") // Composition has already released the key.
        view.retire(); await view.session.waitUntilSuspended()
    }

    func testMappingChangesDoNotRetargetAHeldKeyOrItsRelease() async throws {
        let name = "NativeHardwarePreferencesTests.\(UUID())"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: name))
        defer { defaults.removePersistentDomain(forName: name) }
        let preferences = TerminalHardwarePreferencesStore(defaults: defaults)
        try preferences.save(.init(modifierMapping: .swapControlAndOption, backspace: .controlBackspace))
        let (coordinator, transport, source, view) = try await setup(preferences: preferences, recordsModifiers: true)
        view.keyRepeat = (delay: 60, interval: 60)
        let left = HardwarePress(.keyboardLeftArrow, modifiers: .alternate)
        view.pressesBegan([left], with: nil)
        let down = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(down, "<down:80:2>")
        try preferences.save(.init(modifierMapping: .optionForCharacters))
        view.pressesBegan([left], with: nil)
        view.pressesEnded([HardwarePress(.keyboardLeftArrow)], with: nil)
        let released = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(released, "<down:80:2><repeat:80:2><up:80:2>")

        // The next physical press uses the changed native-layout policy.
        view.pressesBegan([left], with: nil); view.pressesEnded([left], with: nil)
        view.insertText("é")
        let typed = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(typed, "<down:80:2><repeat:80:2><up:80:2>é")
        view.retire(); await view.session.waitUntilSuspended()
    }

    func testNativeOptionPressStaysNativeUntilReleaseAfterSettingsChange() async throws {
        let name = "NativeHardwarePreferencesTests.\(UUID())"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: name))
        defer { defaults.removePersistentDomain(forName: name) }
        let preferences = TerminalHardwarePreferencesStore(defaults: defaults)
        try preferences.save(.init(modifierMapping: .optionForCharacters))
        let (coordinator, transport, source, view) = try await setup(preferences: preferences, recordsModifiers: true)
        view.keyRepeat = (delay: 60, interval: 60)
        let accent = HardwarePress(.keyboardE, modifiers: .alternate, text: "e")
        view.pressesBegan([accent], with: nil)
        try preferences.save(.init())
        view.pressesBegan([accent], with: nil); view.pressesEnded([accent], with: nil)
        let native = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(native, "")
        view.pressesBegan([accent], with: nil); view.pressesEnded([accent], with: nil)
        let terminal = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(terminal, "<down:8:4><up:8:4>")
        view.retire(); await view.session.waitUntilSuspended()
    }

    func testBackspaceMappingKeepsItsUsageAndNeverChangesSoftwareDeletion() async throws {
        let name = "NativeHardwarePreferencesTests.\(UUID())"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: name))
        defer { defaults.removePersistentDomain(forName: name) }
        let preferences = TerminalHardwarePreferencesStore(defaults: defaults)
        try preferences.save(.init(backspace: .controlBackspace))
        let (coordinator, transport, source, view) = try await setup(preferences: preferences, recordsModifiers: true)
        view.keyRepeat = (delay: 60, interval: 60)
        let backspace = HardwarePress(.keyboardDeleteOrBackspace)
        view.pressesBegan([backspace], with: nil)
        try preferences.save(.init())
        view.pressesBegan([backspace], with: nil); view.pressesEnded([backspace], with: nil)
        let hardware = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(hardware, "<down:42:2><repeat:42:2><up:42:2>")
        try preferences.save(.init(backspace: .controlBackspace))
        view.deleteBackward()
        let software = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(software, "<down:42:2><repeat:42:2><up:42:2><key:42:0>")
        view.setMarkedText("🦀", selectedRange: NSRange(location: 2, length: 0)); view.deleteBackward()
        XCTAssertEqual(view.session.document.text, "")
        view.retire(); await view.session.waitUntilSuspended()
    }

    /// Only the last key pressed repeats, as on a desktop keyboard: a new key
    /// ends the repeat (even one the text system takes), a modifier does not,
    /// and letting go of an earlier key leaves the new one repeating.
    func testOnlyTheLastKeyPressedRepeats() async throws {
        let (coordinator, transport, source, view) = try await setup()
        view.keyRepeat = (delay: 0.05, interval: 0.03)
        let left = HardwarePress(.keyboardLeftArrow), shift = HardwarePress(.keyboardLeftShift)
        view.pressesBegan([left], with: nil)
        try await Task.sleep(for: .milliseconds(250))
        let before = count(try await sent(view, coordinator, source, transport), "<repeat:80>")
        XCTAssertGreaterThan(before, 0)
        view.pressesBegan([shift], with: nil)
        try await Task.sleep(for: .milliseconds(250))
        let withShift = count(try await sent(view, coordinator, source, transport), "<repeat:80>")
        XCTAssertGreaterThan(withShift, before, "a modifier does not end the repeat")
        let letter = HardwarePress(.keyboardA)
        view.pressesBegan([letter], with: nil)
        let stopped = try await sent(view, coordinator, source, transport)
        try await Task.sleep(for: .milliseconds(250))
        let later = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(later, stopped, "a key the text system takes ends the repeat")
        view.pressesEnded([letter, shift, left], with: nil)

        let down = HardwarePress(.keyboardDownArrow), up = HardwarePress(.keyboardUpArrow)
        view.pressesBegan([down], with: nil); view.pressesBegan([up], with: nil)
        view.pressesEnded([down], with: nil)
        try await Task.sleep(for: .milliseconds(250))
        view.pressesEnded([up], with: nil)
        let tail = String(try await sent(view, coordinator, source, transport).dropFirst(stopped.count))
        XCTAssertTrue(tail.hasPrefix("<up:80><down:81><down:82><up:81>"), tail)
        XCTAssertEqual(count(tail, "<repeat:81>"), 0, "the earlier key stopped repeating")
        XCTAssertGreaterThanOrEqual(count(tail, "<repeat:82>"), 2, "letting go of it left the new key repeating")
        view.retire(); await view.session.waitUntilSuspended()
    }

    /// Should UIKit report a held key again itself, that is its repeat: the
    /// view's own stops, so a key never repeats twice over.
    func testAKeyUIKitReportsAgainIsNotAlsoRepeatedHere() async throws {
        let (coordinator, transport, source, view) = try await setup()
        view.keyRepeat = (delay: 0.05, interval: 0.03)
        let right = HardwarePress(.keyboardRightArrow)
        view.pressesBegan([right], with: nil); view.pressesBegan([right], with: nil)
        try await Task.sleep(for: .milliseconds(250))
        view.pressesEnded([right], with: nil)
        let output = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(output, "<down:79><repeat:79><up:79>")
        view.retire(); await view.session.waitUntilSuspended()
    }

    func testPadAndDismissStayPinnedWhenShortcutsScrollOrRotate() async throws {
        let (_, _, _, view) = try await setup()
        let bar = try XCTUnwrap(view.inputAccessoryView)
        let pad = try XCTUnwrap(accessoryButton(view, "Arrow pad"))
        let dismiss = try XCTUnwrap(accessoryButton(view, "Hide keyboard"))
        let scroll = try XCTUnwrap(bar.subviews.compactMap { $0 as? UIScrollView }.first)
        XCTAssertNotNil(pad.configuration?.image)
        for width: CGFloat in [320, 393, 844] {
            bar.frame.size.width = width
            bar.layoutIfNeeded()
            let location = pad.convert(pad.bounds, to: bar)
            XCTAssertGreaterThanOrEqual(location.width, 40)
            XCTAssertEqual(location.height, 44)
            XCTAssertLessThanOrEqual(location.maxX, dismiss.convert(dismiss.bounds, to: bar).minX)
            XCTAssertEqual(dismiss.convert(dismiss.bounds, to: bar).maxX, width - 5, accuracy: 1)
            scroll.contentOffset.x = max(0, scroll.contentSize.width - scroll.bounds.width)
            XCTAssertEqual(location, pad.convert(pad.bounds, to: bar))
            pad.sendActions(for: .touchUpInside)
            bar.layoutIfNeeded()
            XCTAssertTrue(scroll.isHidden)
            for label in ["Left arrow", "Up arrow", "Down arrow", "Right arrow"] {
                let arrow = try XCTUnwrap(accessoryButton(view, label))
                let rect = arrow.convert(arrow.bounds, to: bar)
                XCTAssertGreaterThanOrEqual(rect.width, 32)
                XCTAssertLessThanOrEqual(rect.maxX, location.minX)
            }
            pad.sendActions(for: .touchUpInside)
            XCTAssertFalse(scroll.isHidden)
        }
        view.retire()
        await view.session.waitUntilSuspended()
    }

    func testPadSwitchesInPlaceAndUsesTheLiveCommandHandler() async throws {
        let (coordinator, transport, source, view) = try await setup()
        let pad = try XCTUnwrap(accessoryButton(view, "Arrow pad"))
        let compose = try XCTUnwrap(accessoryButton(view, "Compose command"))
        XCTAssertFalse(compose.isEnabled)
        var drafts = 0
        view.onComposeCommand = { drafts += 1 }
        XCTAssertTrue(compose.isEnabled)
        compose.sendActions(for: .touchUpInside)
        XCTAssertEqual(drafts, 1)
        XCTAssertNotNil(accessoryButton(view, "Terminal commands")?.menu)
        let left = try XCTUnwrap(accessoryButton(view, "Left arrow"))
        XCTAssertTrue(left.superview?.isHidden == true)
        pad.sendActions(for: .touchUpInside)
        XCTAssertTrue(left.superview?.isHidden == false)
        for direction in ["Up", "Down", "Left", "Right"] {
            try XCTUnwrap(accessoryButton(view, "\(direction) arrow")).sendActions(for: .touchUpInside)
        }
        pad.sendActions(for: .touchUpInside)
        XCTAssertTrue(left.superview?.isHidden == true)
        let output = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(output, "<key:82><key:81><key:80><key:79>")
        view.retire()
        compose.sendActions(for: .touchUpInside)
        XCTAssertEqual(drafts, 1)
        await view.session.waitUntilSuspended()
    }

    func testPadDragTurnsWithoutFloodingAndCannotResumeAfterPasteReview() async throws {
        let (coordinator, transport, source, view) = try await setup(recordsModifiers: true)
        let shift = try XCTUnwrap(accessoryButton(view, "Shift modifier"))
        shift.sendActions(for: .touchUpInside)
        view.keyRepeat = (delay: 60, interval: 60)
        view.movePad(by: CGPoint(x: -20, y: 1), starting: true)
        view.movePad(by: CGPoint(x: -31, y: 4), starting: false)
        view.movePad(by: CGPoint(x: -2, y: -30), starting: false)
        view.movePad(by: .zero, starting: false)
        view.movePad(by: CGPoint(x: 3, y: 25), starting: false)
        XCTAssertEqual(shift.accessibilityValue, "Off")
        view.setReviewingPaste(true)
        view.setReviewingPaste(false)
        view.movePad(by: CGPoint(x: 20, y: 1), starting: false)
        view.movePad(by: CGPoint(x: 20, y: 1), starting: true)
        view.movePad(by: .zero, starting: false)
        let output = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(output, "<key:80:1><key:82:1><key:81:1><key:79:0>")
        view.retire()
        await view.session.waitUntilSuspended()
    }

    func testLiftingAHardwareArrowDoesNotStopTheSameDirectionOnThePad() async throws {
        let (coordinator, transport, source, view) = try await setup()
        view.keyRepeat = (delay: 0.1, interval: 0.05)
        let left = HardwarePress(.keyboardLeftArrow)
        view.pressesBegan([left], with: nil)
        view.movePad(by: CGPoint(x: -24, y: 1), starting: true)
        view.pressesEnded([left], with: nil)
        try await Task.sleep(for: .milliseconds(400))
        view.endPadDrag()
        let held = try await sent(view, coordinator, source, transport)
        XCTAssertTrue(held.hasPrefix("<down:80><key:80><up:80>"), held)
        XCTAssertGreaterThan(count(held, "<key:80>"), 1)
        view.movePad(by: CGPoint(x: 0, y: 28), starting: false)
        try await Task.sleep(for: .milliseconds(180))
        let released = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(released, held)
        view.retire()
        await view.session.waitUntilSuspended()
    }

    /// A key-row arrow held down repeats, like the software keyboard's Delete;
    /// a tap still sends one key.
    func testAHeldKeyRowArrowRepeatsAndATapSendsOne() async throws {
        let (coordinator, transport, source, view) = try await setup()
        view.keyRepeat = (delay: 0.05, interval: 0.03)
        try XCTUnwrap(accessoryButton(view, "Arrow pad")).sendActions(for: .touchUpInside)
        let left = try XCTUnwrap(accessoryButton(view, "Left arrow"))
        left.sendActions(for: .touchDown); left.sendActions(for: .touchUpInside)
        try await Task.sleep(for: .milliseconds(150))
        let tap = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(tap, "<key:80>", "a tap is one key")
        left.sendActions(for: .touchDown)
        try await Task.sleep(for: .milliseconds(250))
        left.sendActions(for: .touchUpInside)
        let held = try await sent(view, coordinator, source, transport)
        XCTAssertGreaterThanOrEqual(count(held, "<key:80>"), 4, held)
        try await Task.sleep(for: .milliseconds(150))
        let lifted = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(lifted, held, "the lift ends the repeat")
        // One repeat, then the lift: the lift adds no key of its own.
        view.keyRepeat = (delay: 0.05, interval: 60)
        left.sendActions(for: .touchDown)
        try await Task.sleep(for: .milliseconds(250))
        left.sendActions(for: .touchUpInside)
        let once = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(once, held + "<key:80>", "one repeat, and nothing more at the lift")
        // A finger that slides off, or scrolls the row, ends the hold too.
        left.sendActions(for: .touchDown); left.sendActions(for: .touchCancel)
        try await Task.sleep(for: .milliseconds(150))
        let cancelled = try await sent(view, coordinator, source, transport)
        XCTAssertEqual(cancelled, once)
        view.retire(); await view.session.waitUntilSuspended()
    }
}
#endif
