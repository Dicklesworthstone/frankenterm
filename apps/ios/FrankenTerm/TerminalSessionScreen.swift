import SwiftUI
import UIKit
import Observation
import os
import FrankenTermKit
import FrankenTermSSH
import FrankenTermSSHIntegration
import FrankenTermTerminal

/// One visible, app-owned password editor. It is scoped to the terminal the
/// person is looking at, and can never store or automatically reuse a password.
@MainActor
@Observable
final class MobileSSHPasswordPrompt: WorkspaceSSHPasswordPrompting {
    struct Scope: Equatable, Sendable {
        let workspaceID: UUID, revision: UUID
        let machineID: String
        let destinationRouteIDs: Set<String>
        var hostKeyVerification = false
    }
    private(set) var request: WorkspaceSSHPasswordRequest?
    private(set) var secret = ""
    @ObservationIgnored private var active = false
    @ObservationIgnored private var scope: Scope?
    @ObservationIgnored private var promptOwner: UUID?
    @ObservationIgnored private var continuation: CheckedContinuation<Data, Error>?
    var isActive: Bool { active }

    func setActive(_ value: Bool) {
        active = value
        if !value { cancelCurrent() }
    }
    func setScope(_ value: Scope?, ownerID: UUID? = nil) {
        if scope != value || promptOwner != ownerID { cancelCurrent() }
        scope = value; promptOwner = ownerID
    }
    private func permits(_ request: WorkspaceSSHPasswordRequest) -> Bool {
        guard active, let scope else { return false }
        let authorization = request.authorization
        return scope.workspaceID == authorization.workspaceID && scope.revision == authorization.workspaceRevision
            && scope.hostKeyVerification == (authorization.hostKeyProbe != nil)
            && scope.destinationRouteIDs.contains(authorization.transitForRouteID ?? authorization.routeID)
    }
    func password(for request: WorkspaceSSHPasswordRequest) async throws -> Data {
        try await password(for: request, ownerID: nil)
    }
    func password(for request: WorkspaceSSHPasswordRequest, ownerID: UUID?) async throws -> Data {
        try Task.checkCancellation()
        guard promptOwner == ownerID, permits(request) else { throw SSHAuthenticationError.stale }
        guard self.request == nil, continuation == nil else { throw SSHAuthenticationError.busy }
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                guard !Task.isCancelled, promptOwner == ownerID, permits(request) else {
                    continuation.resume(throwing: CancellationError()); return
                }
                secret = ""; self.request = request; self.continuation = continuation
            }
        } onCancel: { self.cancel(requestID: request.id) }
    }
    nonisolated func cancel(requestID: UUID) {
        Task { @MainActor in self.cancelNow(requestID: requestID) }
    }
    func cancelNow(requestID: UUID) {
        guard request?.id == requestID else { return }
        cancelCurrent()
    }
    private func cancelCurrent() {
        let pending = continuation
        continuation = nil; secret = ""; request = nil
        pending?.resume(throwing: CancellationError())
    }
    var canSubmit: Bool { (1...1024).contains(secret.utf8.count) && !secret.utf8.contains(0) }
    func secretValue(requestID: UUID) -> String { request?.id == requestID ? secret : "" }
    func editSecret(_ value: String, requestID: UUID) {
        guard request?.id == requestID, value.utf8.count <= 1024, !value.utf8.contains(0) else { return }
        secret = value
    }
    func submit(requestID: UUID) {
        guard let request, request.id == requestID, permits(request), canSubmit, let continuation else { return }
        let bytes = Data(secret.utf8)
        self.continuation = nil; secret = ""; self.request = nil
        continuation.resume(returning: bytes)
    }
}

@MainActor
struct MobileSSHPasswordSheet: View {
    @Bindable var prompt: MobileSSHPasswordPrompt
    let request: WorkspaceSSHPasswordRequest
    @FocusState private var focused: Bool
    var body: some View {
        NavigationStack {
            Form {
                Section(request.authorization.transitForRouteID == nil ? "Verified machine" : "Verified jump host") {
                    Text(verbatim: "\(request.authorization.user)@\(request.authorization.host):\(request.authorization.port)")
                        .font(.system(.body, design: .monospaced)).textSelection(.enabled)
                    Text(verbatim: request.authorization.presentedHostKey.fingerprint)
                        .font(.system(.caption, design: .monospaced)).textSelection(.enabled)
                }
                Section {
                    SecureField("SSH password", text: Binding(get: { prompt.secretValue(requestID: request.id) },
                        set: { prompt.editSecret($0, requestID: request.id) }))
                        .textContentType(.password).textInputAutocapitalization(.never).autocorrectionDisabled()
                        .focused($focused).submitLabel(.go)
                        .onSubmit { prompt.submit(requestID: request.id) }
                        .accessibilityIdentifier("ssh.password.field")
                } footer: {
                    Text("The host key matches the workspace saved on this phone. This password is used once and is not saved. This prompt does not change the account's password.")
                }
            }
            .navigationTitle("SSH Password").navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { prompt.cancelNow(requestID: request.id) }
                        .accessibilityIdentifier("ssh.password.cancel")
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Sign In") { prompt.submit(requestID: request.id) }
                        .disabled(!prompt.canSubmit || prompt.request?.id != request.id)
                        .accessibilityIdentifier("ssh.password.submit")
                }
            }
        }
        .interactiveDismissDisabled()
        .task { focused = true }
        .onDisappear { prompt.cancelNow(requestID: request.id) }
    }
}

/// One foreground editor for an exact keyboard-interactive round. Echo policy
/// comes from the bounded server challenge; no response is saved or reused.
@MainActor
@Observable
final class MobileSSHKeyboardInteractivePrompt: WorkspaceSSHKeyboardInteractivePrompting {
    private(set) var request: WorkspaceSSHKeyboardInteractiveRequest?
    private(set) var answers: [String] = []
    @ObservationIgnored private var active = false
    @ObservationIgnored private var scope: MobileSSHPasswordPrompt.Scope?
    @ObservationIgnored private var promptOwner: UUID?
    @ObservationIgnored private var continuation: CheckedContinuation<[Data], Error>?

    func setActive(_ value: Bool) {
        active = value
        if !value { cancelCurrent() }
    }
    func setScope(_ value: MobileSSHPasswordPrompt.Scope?, ownerID: UUID? = nil) {
        if scope != value || promptOwner != ownerID { cancelCurrent() }
        scope = value; promptOwner = ownerID
    }
    private func permits(_ request: WorkspaceSSHKeyboardInteractiveRequest) -> Bool {
        guard active, let scope else { return false }
        let authorization = request.authorization
        return scope.workspaceID == authorization.workspaceID && scope.revision == authorization.workspaceRevision
            && scope.hostKeyVerification == (authorization.hostKeyProbe != nil)
            && scope.destinationRouteIDs.contains(authorization.transitForRouteID ?? authorization.routeID)
    }
    func responses(for request: WorkspaceSSHKeyboardInteractiveRequest) async throws -> [Data] {
        try await responses(for: request, ownerID: nil)
    }
    func responses(for request: WorkspaceSSHKeyboardInteractiveRequest, ownerID: UUID?) async throws -> [Data] {
        try Task.checkCancellation()
        guard promptOwner == ownerID, permits(request) else { throw SSHAuthenticationError.stale }
        guard self.request == nil, continuation == nil else { throw SSHAuthenticationError.busy }
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                guard !Task.isCancelled, promptOwner == ownerID, permits(request) else {
                    continuation.resume(throwing: CancellationError()); return
                }
                answers = Array(repeating: "", count: request.challenge.prompts.count)
                self.request = request; self.continuation = continuation
            }
        } onCancel: { self.cancel(requestID: request.id) }
    }
    nonisolated func cancel(requestID: UUID) {
        Task { @MainActor in self.cancelNow(requestID: requestID) }
    }
    func cancelNow(requestID: UUID) {
        guard request?.id == requestID else { return }
        cancelCurrent()
    }
    private func cancelCurrent() {
        let pending = continuation
        continuation = nil; answers = []; request = nil
        pending?.resume(throwing: CancellationError())
    }
    func answer(at index: Int, requestID: UUID) -> String {
        guard request?.id == requestID, answers.indices.contains(index) else { return "" }
        return answers[index]
    }
    func editAnswer(_ value: String, index: Int, requestID: UUID) {
        guard request?.id == requestID, answers.indices.contains(index), value.utf8.count <= SSHKeyboardInteractiveChallenge.maximumResponseBytes,
              !value.utf8.contains(0) else { return }
        answers[index] = value
    }
    var canSubmit: Bool {
        guard let request, answers.count == request.challenge.prompts.count else { return false }
        return answers.allSatisfy { $0.utf8.count <= SSHKeyboardInteractiveChallenge.maximumResponseBytes && !$0.utf8.contains(0) }
    }
    func submit(requestID: UUID) {
        guard let request, request.id == requestID, permits(request), canSubmit, let continuation else { return }
        let bytes = answers.map { Data($0.utf8) }
        self.continuation = nil; answers = []; self.request = nil
        continuation.resume(returning: bytes)
    }
}

@MainActor
struct MobileSSHKeyboardInteractiveSheet: View {
    @Bindable var prompt: MobileSSHKeyboardInteractivePrompt
    let request: WorkspaceSSHKeyboardInteractiveRequest
    @FocusState private var focused: Int?

    private func answer(_ index: Int) -> Binding<String> {
        Binding(get: { prompt.answer(at: index, requestID: request.id) },
                set: { prompt.editAnswer($0, index: index, requestID: request.id) })
    }

    var body: some View {
        NavigationStack {
            Form {
                Section(request.authorization.transitForRouteID == nil ? "Verified machine" : "Verified jump host") {
                    Text(verbatim: "\(request.authorization.user)@\(request.authorization.host):\(request.authorization.port)")
                        .font(.system(.body, design: .monospaced)).textSelection(.enabled)
                    Text(verbatim: request.authorization.presentedHostKey.fingerprint)
                        .font(.system(.caption, design: .monospaced)).textSelection(.enabled)
                }
                Section {
                    if !request.challenge.name.isEmpty { Text(verbatim: request.challenge.name) }
                    if !request.challenge.instruction.isEmpty { Text(verbatim: request.challenge.instruction) }
                    ForEach(request.challenge.prompts.indices, id: \.self) { index in
                        let field = request.challenge.prompts[index]
                        VStack(alignment: .leading, spacing: 8) {
                            Text(verbatim: field.text.isEmpty ? "Response \(index + 1)" : field.text)
                            Group {
                                if field.echo {
                                    TextField("Response", text: answer(index))
                                } else {
                                    SecureField("Response", text: answer(index))
                                }
                            }
                            .textInputAutocapitalization(.never).autocorrectionDisabled()
                            .focused($focused, equals: index).submitLabel(.continue)
                            .onSubmit {
                                if index + 1 < request.challenge.prompts.count { focused = index + 1 }
                                else { prompt.submit(requestID: request.id) }
                            }
                            .accessibilityLabel(field.text.isEmpty ? "Response \(index + 1)" : field.text)
                            .accessibilityIdentifier("ssh.interactive.response.\(index)")
                        }
                    }
                } header: {
                    Text("Server challenge · Round \(request.challenge.round)")
                } footer: {
                    Text("""
                        This verified server supplied the challenge. Responses are used only for this sign-in and never saved. \
                        With no fields, Continue acknowledges the message.
                        """)
                }
            }
            .navigationTitle("SSH Verification").navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { prompt.cancelNow(requestID: request.id) }
                        .accessibilityIdentifier("ssh.interactive.cancel")
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Continue") { prompt.submit(requestID: request.id) }
                        .disabled(!prompt.canSubmit || prompt.request?.id != request.id)
                        .accessibilityIdentifier("ssh.interactive.submit")
                }
            }
        }
        .interactiveDismissDisabled()
        .task { focused = request.challenge.prompts.isEmpty ? nil : 0 }
        .onDisappear { prompt.cancelNow(requestID: request.id) }
    }
}

enum MobileSSHAuthenticationSheetRequest: Identifiable {
    case password(WorkspaceSSHPasswordRequest)
    case keyboardInteractive(WorkspaceSSHKeyboardInteractiveRequest)
    var id: UUID {
        switch self {
        case let .password(request): request.id
        case let .keyboardInteractive(request): request.id
        }
    }
    var hostKeyVerification: Bool {
        switch self {
        case let .password(request): request.authorization.hostKeyProbe != nil
        case let .keyboardInteractive(request): request.authorization.hostKeyProbe != nil
        }
    }
    var workspaceID: UUID {
        switch self {
        case let .password(request): request.authorization.workspaceID
        case let .keyboardInteractive(request): request.authorization.workspaceID
        }
    }
}

/// App-wide live-connection services over the app's single WorkspaceStore: one
/// input coordinator, one durable shell-creation journal and one connection
/// manager (which owns the authentication broker's foreground state).
@MainActor
final class MobileConnections {
    let coordinator: TerminalInputCoordinator
    let manager: WorkspaceSSHConnectionManager
    /// Durable record of sessions whose input may have unknown remote effects.
    let journal: TerminalSessionJournal
    let passwordPrompt = MobileSSHPasswordPrompt()
    let keyboardInteractivePrompt = MobileSSHKeyboardInteractivePrompt()
    var authenticationPrompt: MobileSSHAuthenticationSheetRequest? {
        guard fileAuthenticationScope == nil else { return nil }
        return pendingAuthenticationPrompt.flatMap { $0.hostKeyVerification ? nil : $0 }
    }
    func fileAuthenticationPrompt(for ownerID: UUID, target: TerminalRemoteFilesTarget) -> MobileSSHAuthenticationSheetRequest? {
        guard let scope = fileAuthenticationScope, scope.ownerID == ownerID, scope.target == .terminal(target) else { return nil }
        return pendingAuthenticationPrompt.flatMap { $0.hostKeyVerification ? nil : $0 }
    }
    func fileAuthenticationPrompt(for ownerID: UUID, selection: WorkspaceSSHConnectionSelection) -> MobileSSHAuthenticationSheetRequest? {
        guard let scope = fileAuthenticationScope, scope.ownerID == ownerID, scope.target == .selection(selection) else { return nil }
        return pendingAuthenticationPrompt.flatMap { $0.hostKeyVerification ? nil : $0 }
    }
    var hostKeyVerificationPrompt: MobileSSHAuthenticationSheetRequest? {
        pendingAuthenticationPrompt.flatMap { $0.hostKeyVerification ? $0 : nil }
    }
    private var pendingAuthenticationPrompt: MobileSSHAuthenticationSheetRequest? {
        if let request = passwordPrompt.request { return .password(request) }
        if let request = keyboardInteractivePrompt.request { return .keyboardInteractive(request) }
        return nil
    }
    private let broker: SSHAuthenticationBroker
    private let store: WorkspaceStore
    private var passwordLifecycle: Task<Void, Never>?
    private var terminalAuthenticationScope: MobileSSHPasswordPrompt.Scope?
    private struct TerminalAuthenticationOwner {
        let id: UUID
        let workspaceID: UUID
        let revision: UUID
        let machineID: String
    }
    private var terminalAuthenticationOwner: TerminalAuthenticationOwner?
    private var hostKeyScope: (id: UUID, cancel: () -> Void)?
    private enum FileAuthenticationTarget: Equatable {
        case terminal(TerminalRemoteFilesTarget)
        case selection(WorkspaceSSHConnectionSelection)
    }
    private struct FileAuthenticationScope {
        let id: UUID
        let ownerID: UUID
        let target: FileAuthenticationTarget
    }
    private var fileAuthenticationScope: FileAuthenticationScope?
    // Failed cleanup retains its existing bounded connection/model owner even
    // after SwiftUI removes the screen. Never manufacture a replacement owner
    // or forget an unresolved protected-storage write to make room for a shell.
    private var pendingCleanup: [UUID: TerminalSessionController] = [:]
    private var pendingFileCleanup: [UUID: TerminalRemoteFilesController] = [:]

    /// `signer` defaults to the protected Keychain signer; tests inject one,
    /// and may shorten how long an unanswering server takes to be reported.
    init(store: WorkspaceStore, journalDirectory: URL,
         journalIdentifier: String = "primary",
         signer: any WorkspaceSSHSigning = AppleSSHCredentialSigner(),
         liveness: WorkspaceSSHLiveness = .standard) throws {
        let broker = SSHAuthenticationBroker(store: store, signer: signer,
                                             support: WorkspaceNativeSSHAuthentication.routeSupport)
        self.broker = broker; self.store = store
        coordinator = try TerminalInputCoordinator()
        journal = try TerminalSessionJournal(directory: journalDirectory, identifier: journalIdentifier)
        // Machines with a FrankenTerm mux are attached to like the desktop app
        // does: the same panes, through the Rust mux client.
        manager = WorkspaceSSHConnectionManager(store: store, broker: broker, journal: journal,
                                                coordinator: coordinator, liveness: liveness,
                                                muxClientFactory: { try NativeMuxClient() }, passwordPrompter: passwordPrompt,
                                                keyboardInteractivePrompter: keyboardInteractivePrompt)
    }

    func setAuthenticationForeground(_ active: Bool) {
        passwordPrompt.setActive(active)
        keyboardInteractivePrompt.setActive(active)
        let prior = passwordLifecycle, broker = broker
        passwordLifecycle = Task {
            await prior?.value
            await broker.setPasswordForeground(active)
        }
    }

    func setAuthenticationScope(_ scope: MobileSSHPasswordPrompt.Scope?) {
        guard scope?.hostKeyVerification != true else { return }
        terminalAuthenticationScope = scope
        if hostKeyScope == nil, fileAuthenticationScope == nil { applyTerminalAuthenticationScope() }
    }

    /// Every terminal attempt carries its exact controller owner, even when
    /// two tabs use the same account and route. Machine-level navigation still
    /// supplies the reviewed route scope; it cannot redirect a delayed prompt.
    func selectTerminalAuthenticationOwner(_ controller: TerminalSessionController?) {
        terminalAuthenticationOwner = controller.map {
            TerminalAuthenticationOwner(id: $0.id, workspaceID: $0.target.workspaceID,
                                        revision: $0.target.revision, machineID: $0.target.machineID)
        }
        if hostKeyScope == nil, fileAuthenticationScope == nil { applyTerminalAuthenticationScope() }
    }

    /// A retained hidden scene may finish cleanup after another scene took
    /// ownership. It can retire only its own previously installed controller.
    func releaseTerminalAuthenticationOwner(_ expectedControllerID: UUID) {
        guard terminalAuthenticationOwner?.id == expectedControllerID else { return }
        terminalAuthenticationOwner = nil
        if hostKeyScope == nil, fileAuthenticationScope == nil { applyTerminalAuthenticationScope() }
    }

    private func applyTerminalAuthenticationScope() {
        let owner = terminalAuthenticationOwner.flatMap { owner -> UUID? in
            guard let scope = terminalAuthenticationScope, scope.workspaceID == owner.workspaceID,
                  scope.revision == owner.revision, scope.machineID == owner.machineID else { return nil }
            return owner.id
        }
        applyAuthenticationScope(terminalAuthenticationScope, ownerID: owner)
    }

    func authenticationPrompters(for controllerID: UUID) -> WorkspaceSSHAuthenticationPrompters {
        .init(password: MobileFilesPasswordPrompt(prompt: passwordPrompt, ownerID: controllerID),
              keyboardInteractive: MobileFilesInteractivePrompt(prompt: keyboardInteractivePrompt, ownerID: controllerID))
    }

    private func applyAuthenticationScope(_ scope: MobileSSHPasswordPrompt.Scope?, ownerID: UUID? = nil) {
        passwordPrompt.setScope(scope, ownerID: ownerID)
        keyboardInteractivePrompt.setScope(scope, ownerID: ownerID)
    }

    /// The Keys sheet temporarily owns only the explicitly reviewed route.
    /// Updates from a terminal behind that sheet are retained for restoration,
    /// never allowed to redirect a jump-host password or MFA request.
    func withHostKeyVerificationScope<Value: Sendable>(_ scope: MobileSSHPasswordPrompt.Scope,
        operation: @escaping @MainActor @Sendable () async throws -> Value) async throws -> Value {
        guard passwordPrompt.isActive, scope.hostKeyVerification, scope.destinationRouteIDs.count == 1,
              hostKeyScope == nil, fileAuthenticationScope == nil else { throw SSHAuthenticationError.stale }
        try Task.checkCancellation()
        let id = UUID()
        applyAuthenticationScope(scope)
        let task = Task { try await operation() }
        hostKeyScope = (id, { task.cancel() })
        defer {
            if hostKeyScope?.id == id {
                hostKeyScope = nil
                applyTerminalAuthenticationScope()
            }
        }
        let value = try await withTaskCancellationHandler { try await task.value } onCancel: { task.cancel() }
        guard !task.isCancelled else { throw CancellationError() }
        try Task.checkCancellation()
        return value
    }

    /// Called on explicit cancellation, backgrounding, restore or sheet exit.
    /// The child owns transport/permit teardown; ordinary prompt scope returns
    /// only after that work joins, never behind a still-running probe.
    func cancelHostKeyVerification() {
        hostKeyScope?.cancel()
        if hostKeyScope != nil { applyAuthenticationScope(nil) }
    }

    func checkHostKey(workspaceID: UUID, revision: UUID, routeID: String,
                      replacing: WorkspaceHostKeyPin? = nil) async throws -> WorkspaceRouteProbe.Result {
        let scope = MobileSSHPasswordPrompt.Scope(workspaceID: workspaceID, revision: revision,
            machineID: "host-key-verification", destinationRouteIDs: [routeID], hostKeyVerification: true)
        return try await withHostKeyVerificationScope(scope) { [self] in
            // This activates signing for the explicit probe; it neither opens
            // a terminal nor approves a workspace's durable Connect gate.
            await broker.resume()
            await passwordLifecycle?.value
            try Task.checkCancellation()
            return await WorkspaceRouteProbe.run(workspaceID: workspaceID, expectedRevision: revision,
                routeID: routeID, confirmedByUser: true, store: store, broker: broker,
                passwordPrompter: passwordPrompt, keyboardInteractivePrompter: keyboardInteractivePrompt,
                replacing: replacing)
        }
    }

    /// Admits connections and retries any cleanup that failed earlier. Sessions
    /// run until the user closes them: leaving the foreground does not suspend
    /// the manager (a dropped connection reconnects on return instead).
    func activate() async {
        for controller in Array(pendingCleanup.values) { await controller.retryCleanup() }
        for controller in Array(pendingFileCleanup.values) { await controller.retryCleanup() }
        await manager.resume()
        await passwordLifecycle?.value
        await broker.setPasswordForeground(passwordPrompt.isActive)
    }

    fileprivate func retainForCleanup(_ controller: TerminalSessionController) {
        pendingCleanup[controller.id] = controller
    }
    fileprivate func releaseCleanup(_ id: UUID) { pendingCleanup[id] = nil }

    /// A separate SFTP connection uses the current terminal's exact account
    /// and reviewed route choices. Its exact owner presents password/MFA.
    func connectFiles(_ target: TerminalRemoteFilesTarget, ownerID: UUID) async throws -> WorkspaceSSHConnection {
        let scope = MobileSSHPasswordPrompt.Scope(workspaceID: target.workspaceID, revision: target.revision,
            machineID: target.machineID, destinationRouteIDs: [target.route.id])
        let manager = manager
        return try await connectFiles(scope: scope, target: .terminal(target), ownerID: ownerID) { prompts in
            try await manager.connect(workspaceID: target.workspaceID, expectedRevision: target.revision,
                machineID: target.machineID, routeID: target.route.id, authentication: target.authentication,
                confirmedByUser: true, attachMux: false, selection: target.route.selectedConnection,
                purpose: .fileTransfer, authenticationPrompters: prompts)
        }
    }

    /// A separately reviewed route can use SFTP without creating a shell or
    /// requiring an existing terminal, including SFTP-only server accounts.
    func connectFiles(selection: WorkspaceSSHConnectionSelection, ownerID: UUID) async throws -> WorkspaceSSHConnection {
        let scope = MobileSSHPasswordPrompt.Scope(workspaceID: selection.workspaceID, revision: selection.expectedRevision,
            machineID: selection.machineID, destinationRouteIDs: [selection.routeID])
        let manager = manager
        return try await connectFiles(scope: scope, target: .selection(selection), ownerID: ownerID) { prompts in
            try await manager.connect(workspaceID: selection.workspaceID, expectedRevision: selection.expectedRevision,
                machineID: selection.machineID, routeID: selection.routeID, authentication: selection.authentication,
                confirmedByUser: true, attachMux: false, selection: selection, purpose: .fileTransfer,
                authenticationPrompters: prompts)
        }
    }

    private func connectFiles(scope: MobileSSHPasswordPrompt.Scope, target: FileAuthenticationTarget, ownerID: UUID,
        operation: @escaping @MainActor @Sendable (WorkspaceSSHAuthenticationPrompters) async throws -> WorkspaceSSHConnection) async throws -> WorkspaceSSHConnection {
        guard passwordPrompt.isActive, hostKeyScope == nil, fileAuthenticationScope == nil,
              passwordPrompt.request == nil, keyboardInteractivePrompt.request == nil else {
            throw SSHAuthenticationError.stale
        }
        try Task.checkCancellation()
        let id = UUID()
        applyAuthenticationScope(scope, ownerID: id)
        let prompts = WorkspaceSSHAuthenticationPrompters(
            password: MobileFilesPasswordPrompt(prompt: passwordPrompt, ownerID: id),
            keyboardInteractive: MobileFilesInteractivePrompt(prompt: keyboardInteractivePrompt, ownerID: id))
        let task = Task { try await operation(prompts) }
        fileAuthenticationScope = FileAuthenticationScope(id: id, ownerID: ownerID, target: target)
        defer {
            if fileAuthenticationScope?.id == id {
                fileAuthenticationScope = nil
                applyTerminalAuthenticationScope()
            }
        }
        // A late successful return is retained by the file owner before its
        // cancellation check, so cleanup never loses a published connection.
        return try await withTaskCancellationHandler { try await task.value } onCancel: { task.cancel() }
    }

    func retainFileCleanup(_ controller: TerminalRemoteFilesController) { pendingFileCleanup[controller.id] = controller }
    func releaseFileCleanup(_ id: UUID) { pendingFileCleanup[id] = nil }
}

/// The owner token travels with this exact connection attempt, including jump
/// hosts. A queued request for another owner cannot borrow the same account's
/// visible terminal or Files editor, or receive its answers.
private struct MobileFilesPasswordPrompt: WorkspaceSSHPasswordPrompting {
    let prompt: MobileSSHPasswordPrompt
    let ownerID: UUID
    func password(for request: WorkspaceSSHPasswordRequest) async throws -> Data {
        try await prompt.password(for: request, ownerID: ownerID)
    }
    func cancel(requestID: UUID) { prompt.cancel(requestID: requestID) }
}

private struct MobileFilesInteractivePrompt: WorkspaceSSHKeyboardInteractivePrompting {
    let prompt: MobileSSHKeyboardInteractivePrompt
    let ownerID: UUID
    func responses(for request: WorkspaceSSHKeyboardInteractiveRequest) async throws -> [Data] {
        try await prompt.responses(for: request, ownerID: ownerID)
    }
    func cancel(requestID: UUID) { prompt.cancel(requestID: requestID) }
}

/// One ready route, with its available configured keys in the workspace's
/// order. A mux route attaches to existing FrankenTerm panes rather than
/// starting a shell. Readiness never authorizes unrelated Keychain identities.
struct TerminalSessionRoute: Hashable, Sendable {
    let id: String, credentialIDs: [String], host: String, port: UInt16
    var authenticationChoices: [WorkspaceSSHAuthenticationChoice]? = nil
    /// A reviewed route pins the destination and every ordered jump occurrence
    /// to one permitted method for this scene and revision, including retries.
    var selectedConnection: WorkspaceSSHConnectionSelection? = nil
    /// A key-first choice can still require a foreground second factor. This
    /// permission never infers partial success or changes candidate ordering.
    var allowsKeyboardInteractiveContinuation = false
    var promptingJump = false
    var mux = false
    var sessionCreation: TerminalSessionCreation = .onSelect
    var jumpHost: String? = nil
    var jumpPort: UInt16? = nil

    /// Only the first SSH endpoint must be reachable from this device. The
    /// destination's private address is resolved and reached by its jump host.
    var networkHost: String { jumpHost ?? host }
    var networkPort: UInt16 { jumpHost == nil ? port : (jumpPort ?? 22) }
    var choices: [WorkspaceSSHAuthenticationChoice] {
        authenticationChoices ?? credentialIDs.map(WorkspaceSSHAuthenticationChoice.publicKey)
    }
    var requiresAuthenticationPrompt: Bool {
        allowsKeyboardInteractiveContinuation || promptingJump || choices.contains(where: \.requiresForegroundPrompt)
    }
}

/// A machine to open and its ready routes, the chosen or preferred one first.
struct TerminalSessionTarget: Hashable, Sendable {
    let workspaceID: UUID, revision: UUID
    let machineID: String, machineName: String
    /// Never empty.
    let routes: [TerminalSessionRoute]
    /// The machine theme as the terminal's base palette, and its background.
    let basePalette: [UInt8]?, background: String?
    let font: WorkspaceDocument.Font?
    var requiresAuthenticationPrompt: Bool { routes.contains(where: \.requiresAuthenticationPrompt) }

    init(workspaceID: UUID, revision: UUID, machineID: String, machineName: String,
         routes: [TerminalSessionRoute], theme: WorkspaceDocument.Theme? = nil) {
        precondition(!routes.isEmpty, "a session target needs a route")
        self.workspaceID = workspaceID; self.revision = revision; self.machineID = machineID
        self.machineName = machineName; self.routes = routes
        basePalette = theme?.terminalBasePalette; background = theme?.background
        font = theme?.font
    }

    /// The same routes under another theme.
    func wearing(_ theme: WorkspaceDocument.Theme) -> TerminalSessionTarget {
        .init(workspaceID: workspaceID, revision: revision, machineID: machineID, machineName: machineName,
              routes: routes, theme: theme)
    }

    func restricted(to route: TerminalSessionRoute) -> TerminalSessionTarget {
        .init(copying: self, route: route)
    }

    private init(copying source: TerminalSessionTarget, route: TerminalSessionRoute) {
        workspaceID = source.workspaceID; revision = source.revision
        machineID = source.machineID; machineName = source.machineName; routes = [route]
        basePalette = source.basePalette; background = source.background; font = source.font
    }

    /// The order to try the routes in: first hops this device can reach now first
    /// (see WorkspaceRouteNetwork.isLikelyReachable), each group in the
    /// machine's own order.
    func attemptOrder(isLikelyReachable: (String) -> Bool = WorkspaceRouteNetwork.isLikelyReachable) -> [TerminalSessionRoute] {
        let reachable = routes.map { isLikelyReachable($0.networkHost) }
        return routes.indices.filter { reachable[$0] }.map { routes[$0] }
            + routes.indices.filter { !reachable[$0] }.map { routes[$0] }
    }

    /// Whether light chrome reads better over this background: its relative
    /// luminance is below 0.179, where black and white text contrast equally.
    /// No theme means the black default.
    static func isDark(_ hex: String?) -> Bool {
        guard let hex, let value = UInt32(hex.dropFirst().prefix(6), radix: 16) else { return true }
        func linear(_ shift: UInt32) -> Double {
            let component = Double(value >> shift & 0xFF) / 255
            return component <= 0.04045 ? component / 12.92 : pow((component + 0.055) / 1.055, 2.4)
        }
        return 0.2126 * linear(16) + 0.7152 * linear(8) + 0.0722 * linear(0) < 0.179
    }
}

/// Public metadata from one successful connection, never a credential or
/// authority that may be reused after its source controller is replaced.
struct TerminalRemoteFilesTarget: Equatable, Sendable {
    let controllerID: UUID, connectionID: UUID, workspaceID: UUID, revision: UUID
    let machineID: String, machineName: String, host: String, user: String
    let port: UInt16
    let route: TerminalSessionRoute
    let authentication: WorkspaceSSHAuthenticationChoice
}

/// Publishes each owned FTSF frame from the Rust model to the native view.
@MainActor
private final class TerminalFramePresenter: TerminalModelDelivery {
    let source: TerminalSource
    private let connection: WorkspaceSSHConnection
    weak var view: NativeTerminalView?
    weak var clipboard: NativeTerminalClipboardController?
    // The scene fences delivery synchronously, before the model actor applies
    // its hide. An already-captured obsolete frame cannot restart hidden work.
    var acceptsFrames = false
    var onUnavailable: ((TerminalRenderError) -> Void)?
    var onInterruptedInput: (([TerminalInputOutcome]) -> Void)?
    init(source: TerminalSource, connection: WorkspaceSSHConnection) {
        self.source = source; self.connection = connection
    }

    func present(_ presentation: TerminalModelPresentation, source: TerminalSource) async throws {
        guard source == self.source else { throw TerminalInputError.stale }
        guard acceptsFrames else { return }
        switch presentation {
        case let .frame(bytes):
            try view?.submit(bytes, source: source)
            try clipboard?.receiveFrame(bytes, source: source)
        case let .unavailable(reason): onUnavailable?(reason)
        }
    }
    /// Metadata-only, idempotent acceptance of normal AND final outcome batches.
    /// No input bytes or unbounded receipt history survive here. The durable
    /// journal's conservative uncertainty is not resolved by local acceptance.
    func receive(_ outcomes: [TerminalInputOutcome], source: TerminalSource) async throws {
        guard source == self.source, outcomes.count <= 64,
              outcomes.allSatisfy({ $0.receipt.source == source }) else { throw TerminalInputError.stale }
        // The exact journal epoch outlives native close. Publish content-free
        // evidence before the pump can acknowledge this batch, including final
        // cleanup outcomes delivered after the view has retired.
        try await connection.recordInput(outcomes, source: source)
        if outcomes.contains(where: {
            switch $0.disposition {
            case .connectionLost, .definitelyNotWritten, .cancelledAfterPrefix: true
            case .transportAccepted, .cancelledBeforeWrite: false
            }
        }) {
            onInterruptedInput?(outcomes)
        }
    }
}

/// The workspace scene owns its one keyboard and all navigation bindings.
/// Detachment must succeed before the source and its canonical model retire.
@MainActor
protocol TerminalSessionFocus: AnyObject {
    /// Existing sessions may keep running while iOS permits it; starting a
    /// remote terminal requires the owning scene's current foreground admission.
    var permitsTerminalCreation: Bool { get }
    /// Capture may finish through a temporary system prompt while this
    /// workspace remains on screen. Actual backgrounding retires the evidence;
    /// reviewing or copying it separately requires the foreground.
    var permitsHostKeyMismatchCapture: Bool { get }
    /// Whether this machine is the one on screen now; a session connecting in
    /// the background waits to attach its view until it is.
    func shows(machineID: String) -> Bool
    func shows(controllerID: UUID, machineID: String) -> Bool
    /// Whether this controller remains the active selection during a brief
    /// foreground deactivation (such as iOS's "Allow Paste" permission alert),
    /// before any backgrounding, screen dismissal, or selection switch.
    func retainsSelectionDuringTransientDeactivation(controllerID: UUID, machineID: String) -> Bool
    /// A terminal on this machine ended or was lost: only New Session may
    /// start another shell there.
    func requiresNewSession(_ machineID: String) -> Bool
    func attach(machineID: String, source: TerminalSource,
                encoder: any TerminalKeyboardEncoding) async throws -> TerminalKeyboardSession
    func attach(controllerID: UUID, machineID: String, source: TerminalSource,
                encoder: any TerminalKeyboardEncoding) async throws -> TerminalKeyboardSession
    func detach(machineID: String, source: TerminalSource) async throws
    func inputRetired(machineID: String)
    func inputRetired(controllerID: UUID, machineID: String)
    /// A tap on the terminal asked for the keyboard back.
    func activateKeyboard(showKeyboard: Bool, source: TerminalSource?) async
    /// The user picked a text size on one terminal; every terminal follows.
    func fontSizeChanged(_ size: Double)
}

extension TerminalSessionFocus {
    func activateKeyboard() async { await activateKeyboard(showKeyboard: true, source: nil) }
    func shows(controllerID: UUID, machineID: String) -> Bool { shows(machineID: machineID) }
    func retainsSelectionDuringTransientDeactivation(controllerID: UUID, machineID: String) -> Bool {
        shows(controllerID: controllerID, machineID: machineID)
    }
    func attach(controllerID: UUID, machineID: String, source: TerminalSource,
                encoder: any TerminalKeyboardEncoding) async throws -> TerminalKeyboardSession {
        try await attach(machineID: machineID, source: source, encoder: encoder)
    }
    func inputRetired(controllerID: UUID, machineID: String) { inputRetired(machineID: machineID) }
}

/// Owns one direct-SSH connection, PTY, model and native display. Keyboard
/// generations come from the workspace scene's existing navigation owner.
@MainActor
@Observable
final class TerminalSessionController {
    enum Phase: Equatable {
        case idle, connecting, ready, live
        /// No route reached a signed-in connection, so no shell started and
        /// nothing was sent.
        case couldNotConnect(WorkspaceConnectionHelp)
        case ended(String)
        case failed(String)
    }
    let id = UUID()
    /// Nil is the legacy machine-owned primary. An explicit UUID is a stable
    /// local tab slot, independent of this controller and its SSH incarnation.
    let terminalSessionID: UUID?
    private(set) var phase: Phase = .idle { didSet { if phase != oldValue { onChange?() } } }
    /// The route being tried, then the one connected.
    private(set) var route: TerminalSessionRoute
    private(set) var credentialID: String?
    /// A paste payload may arrive after UIKit has freed the previous view
    /// and reused its address. Each installation gets a distinct identity.
    private(set) var terminal: NativeTerminalView? {
        didSet {
            if terminal !== oldValue { terminalViewID = terminal == nil ? nil : UUID() }
        }
    }
    private(set) var terminalViewID: UUID?
    @ObservationIgnored private weak var previousScreenView: NativeTerminalView?
    /// True only after every owned cleanup operation actually succeeds.
    private(set) var settled = false { didSet { if settled != oldValue { onChange?() } } }
    /// The connection went away underneath a live session (lost, failed, or
    /// the server stopped answering): worth reconnecting. A remote exit or a
    /// close on this phone is not a drop. A retry of a drop that cannot reach
    /// the machine is still one: the network may be back for the next try.
    private(set) var dropped = false
    /// Other panes and history queries remain available on this attachment.
    var paneTooLargeToView: Bool { phase == .live && muxState?.paneTooLargeToView == true }
    @ObservationIgnored private let retriesDrop: Bool
    private(set) var cleanupFailure: String?
    var remoteFilesTarget: TerminalRemoteFilesTarget? {
        guard !stopped, phase == .ready || phase == .live, let connection, let authenticatedSelection,
              authenticatedSelection.routeID == route.id else { return nil }
        return .init(controllerID: id, connectionID: connection.id, workspaceID: target.workspaceID,
            revision: target.revision, machineID: target.machineID, machineName: target.machineName,
            host: connection.host, user: connection.user, port: connection.port,
            route: route, authentication: authenticatedSelection.authentication)
    }
    /// Public route/sign-in metadata from this exact live connection. An extra
    /// terminal never retries another account or silently chooses another hop.
    var additionalTerminalTarget: TerminalSessionTarget? {
        guard !stopped, phase == .live, !attachedToMux, !route.mux,
              let authenticatedSelection, authenticatedSelection.routeID == route.id,
              let connection else { return nil }
        var selected = route
        selected.authenticationChoices = [authenticatedSelection.authentication]
        selected.selectedConnection = connection.successfulConnectionSelection
        selected.mux = false
        selected.sessionCreation = .manual
        return target.restricted(to: selected)
    }

    /// A new tab that is still opening; nil once it opened (the tab itself
    /// says so) or failed (a dismissable problem says why). Bounded
    /// presentation only: neither a request to replay nor authority for a
    /// later pane.
    private(set) var persistentShellNotice: String?
    @ObservationIgnored private var reportedShellCreation: UUID?

    private static func boundedShellNotice(_ value: String, bytes: Int = 1024) -> String {
        String(decoding: value.utf8.prefix(bytes), as: UTF8.self)
    }

    private func rememberPersistentShellOutcome(_ state: TerminalMuxControl.State) {
        guard let creation = state.shellCreation else { return }
        switch creation.outcome {
        case .queued, .awaitingReply: persistentShellNotice = creation.message
        case .created: persistentShellNotice = nil
        case .failed:
            persistentShellNotice = nil
            // Once per request: state updates repeat the outcome.
            guard reportedShellCreation != creation.plan.id else { return }
            reportedShellCreation = creation.plan.id
            interactionProblem = Self.boundedShellNotice(creation.message)
        }
    }

    var canCreatePersistentShell: Bool {
        !stopped && phase == .live && attachedToMux && hasFocusedPresentation
            && focus?.permitsTerminalCreation == true && !overviewBlocking && !paneNavigationBusy
            && !localInputNeedsDecision && clipboard?.blocksKeyboardActivation != true
            && historyInspection == nil && !historyReturning && !muxSearchPresented
            && muxControl?.canCreateShell == true
    }

    /// A new tab on the machine's mux, like a new tab on the desktop: the
    /// server's default shell in the shown pane's workspace. No pane, working
    /// directory or command is inherited. The transport shows the new pane as
    /// soon as the server lists it.
    func newPersistentShell() {
        guard canCreatePersistentShell, let control = connection?.muxControl else { return }
        do {
            let state = control.current
            let workspace = state.panes.first(where: { $0.paneId == state.shown })?.workspace ?? "default"
            try control.requestShellCreation(try control.prepareShellCreation(workspace: workspace))
            interactionProblem = nil
            rememberPersistentShellOutcome(control.current)
        } catch { interactionProblem = error.localizedDescription }
    }

    func makeRemoteFiles(scene: WorkspaceTerminalScene) throws -> TerminalRemoteFilesController {
        guard let target = remoteFilesTarget else { throw WorkspaceSSHConnectionError.stale }
        return TerminalRemoteFilesController(target: target, source: self, scene: scene, connections: connections)
    }

    /// Details from this owner's actual refused handshake. Failed-start
    /// cleanup closes its transport without erasing the review; explicit
    /// retirement, replacement and app backgrounding discard it.
    private(set) var hostKeyMismatch: WorkspaceSSHConnectionHostKeyMismatch?
    @ObservationIgnored private var hostKeyMismatchGeneration = UUID()
    /// What an ended connection left known about the person's input. A later
    /// session on this machine keeps it until they dismiss it: a new live
    /// frame says nothing about whether the earlier input arrived.
    private(set) var inputDelivery: TerminalInputDelivery
    @ObservationIgnored private var preserveUnansweredOnStop = false
    private(set) var inputNoticeFailure: String?
    var inputDeliveryMessage: String? {
        guard let message = inputDelivery.message(machine: target.machineName) else { return nil }
        return inputNoticeFailure.map { message + " " + $0 } ?? message
    }
    /// Exact durable epochs behind the recovery notice. Continuing a new
    /// connection does not acknowledge them, and output cannot clear them.
    @ObservationIgnored private var inputRecoveryRecords: [TerminalSessionRecord] = []
    @ObservationIgnored private var inputNoticeDismissal: Task<Void, Never>?
    /// A best-effort detail hint; the journal protects process-crash gaps.
    @ObservationIgnored private let unansweredInput: TerminalUnansweredInput
    private(set) var interactionProblem: String?
    private(set) var localInputRecovery: TerminalKeyboardRecovery?
    private(set) var resolvingLocalInput = false
    private(set) var historyInspection: TerminalHistoryInspection?
    private(set) var historyReturnBookmark: TerminalHistoryBookmark?
    private(set) var historyReturning = false
    private(set) var retainedOutput: TerminalRetainedOutput?
    private(set) var retainedOutputFailure: String?
    /// The machine's mux panes and the one on screen, when this session is
    /// attached to its FrankenTerm mux rather than a shell of its own.
    private(set) var muxState: TerminalMuxControl.State?
    /// The mux pane on screen has a busy server that keeps refusing to send
    /// its screen; the connection keeps asking and this clears when it answers.
    var shownMuxPaneWaiting: Bool {
        guard let state = muxState, let shown = state.shown else { return false }
        return state.waiting.contains(shown)
    }
    /// Output arrived that this machine has not had on screen since: the
    /// shell's while it was away, or any of its mux panes'. Read from the
    /// machine strip, which updates while the machine is off screen.
    var hasUnseenOutput: Bool { unseenShellOutput || unreadMuxPanes }
    private var unseenShellOutput = false
    private var unreadMuxPanes = false
    /// The attachment whose notice the screen has shown; each says it once.
    @ObservationIgnored private weak var noticedMux: TerminalMuxControl?
    /// No mux answered on this machine, so this session is a new shell.
    private(set) var shellOnly = false
    /// This session showed the machine's mux panes, so a retry after it
    /// drops attaches to them again rather than waiting for New Session.
    @ObservationIgnored private(set) var attachedToMux = false
    /// A local restriction, fixed before opening the SSH command channel.
    let muxAccessMode: TerminalMuxAccessMode
    private(set) var requiresExistingMux: Bool
    var isViewingOnly: Bool { connection?.muxControl?.accessMode == .viewOnly }
    /// Observers and shared-size input clients keep the authoritative grid.
    /// Keyboard permission alone never grants shared resize authority.
    var keepsSharedMuxSize: Bool { connection?.muxControl?.accessMode.controlsSize == false }
    /// A local viewing preference for this controller, retained when its pane
    /// view is rebuilt. It never changes the mux access mode or remote size.
    private(set) var prefersReadableViewport = false
    private(set) var viewportModeGeneration = UUID()
    var ownsViewportPan: Bool { prefersReadableViewport && terminal?.ownsViewportPan == true }
    var canAdjustLocalViewport: Bool {
        !stopped && phase == .live && keepsSharedMuxSize && hasFocusedPresentation
            && !overviewBlocking && !clipboardIsPresenting && !localInputNeedsDecision
            && !paneNavigationBusy && terminal?.isSceneActive == true
    }
    let target: TerminalSessionTarget
    /// The scene's hook for phase and settlement changes: it starts the next
    /// background connection and reconnects dropped sessions from here.
    @ObservationIgnored var onChange: (@MainActor () -> Void)?

    @ObservationIgnored private let connections: MobileConnections
    @ObservationIgnored private var connection: WorkspaceSSHConnection?
    @ObservationIgnored private var pump: TerminalSessionPump?
    @ObservationIgnored private var runtime: TerminalModelRuntime?
    @ObservationIgnored private var unadoptedModel: NativeTerminalModel?
    @ObservationIgnored private var keyboard: TerminalKeyboardSession?
    @ObservationIgnored private var keyboardRecoveryObservation: (keyboard: TerminalKeyboardSession, token: UUID)?
    @ObservationIgnored private var localInputReset: Task<Void, Never>?
    @ObservationIgnored private var pasteActivation: Task<Void, Never>?
    @ObservationIgnored private let inFlightPasteGate = TerminalInFlightPasteGate()
    @ObservationIgnored private var inFlightPasteResume: Task<Void, Never>?
    @ObservationIgnored private var tapActivation: Task<Void, Never>?
    @ObservationIgnored private var pointerFocusActivation: Task<Void, Never>?
    @ObservationIgnored private weak var focus: (any TerminalSessionFocus)?
    @ObservationIgnored private var attached = false
    @ObservationIgnored private var startup: Task<Void, Never>?
    @ObservationIgnored private var startupID: UUID?
    @ObservationIgnored private var terminalRequested = false
    @ObservationIgnored private var explicitTerminalRequested = false
    @ObservationIgnored private var run: Task<TerminalSessionEnd, Error>?
    @ObservationIgnored private var runObserver: Task<Void, Never>?
    @ObservationIgnored private var cleanup: (id: UUID, task: Task<Void, Never>)?
    @ObservationIgnored private var presenter: TerminalFramePresenter?
    @ObservationIgnored private var clipboard: NativeTerminalClipboardController?
    @ObservationIgnored private var presentation: TerminalPresentationVisibility<TerminalSource>?
    @ObservationIgnored private var presentationVisible = true
    private var hasFocusedPresentation: Bool {
        presentationVisible && focus?.shows(controllerID: id, machineID: target.machineID) == true
    }
    @ObservationIgnored private var overviewBlocking = false
    @ObservationIgnored private var resize: TerminalViewportResize<TerminalSource>?
    @ObservationIgnored private var history: TerminalHistorySelection<TerminalSource>?
    @ObservationIgnored private var lastViewportRevision: UInt64 = 0
    @ObservationIgnored private var stopped = false
    /// The palette the terminal should show, and the one its model has.
    @ObservationIgnored private var basePalette: [UInt8]?
    @ObservationIgnored private var appliedPalette: [UInt8]?
    @ObservationIgnored private var paletteChange: Task<Void, Never>?
    /// Font revisions: the renderer's newest, and the newest the model has.
    @ObservationIgnored private var wantedFontRevision: UInt64 = 1
    @ObservationIgnored private var appliedFontRevision: UInt64 = 1
    @ObservationIgnored private var fontRevisionChange: Task<Void, Never>?
    @ObservationIgnored private var requestedFont: WorkspaceDocument.Font?
    @ObservationIgnored private var historyReturn: Task<Void, Never>?
    @ObservationIgnored private var muxSearchPresented = false
    @ObservationIgnored private var retainedCaptureAttempted = false
    @ObservationIgnored private var retainEndedOutput = true
    @ObservationIgnored private var viewAttachment: Task<Void, Never>?
    @ObservationIgnored private var authenticatedSelection: TerminalRouteAttemptPlan.Selection?
    @ObservationIgnored private var reconnectSelection: TerminalRouteAttemptPlan.Selection?
    /// Bounded public metadata only. A password hop cannot be reconstructed
    /// automatically after destination key refusal; explicit Retry consumes
    /// the remaining plan once, without re-offering already-refused keys.
    @ObservationIgnored private var passwordHopRetryPlan: TerminalRouteAttemptPlan?
    @ObservationIgnored private var passwordMuxRetry = false
    @ObservationIgnored private var paneHandoff: Task<Void, Never>?
    @ObservationIgnored private var requestedMuxPane: Int?
    @ObservationIgnored private var requestedMuxNavigation: TerminalMuxInputRouting.NavigationPlan?
    @ObservationIgnored private var displayedMuxDestination: TerminalMuxInputRouting.Destination?
    /// One joined presentation worker, never one MainActor task per mux event.
    @ObservationIgnored private var muxObservation: TerminalMuxObservation?

    init(target: TerminalSessionTarget, connections: MobileConnections, focus: any TerminalSessionFocus,
         reconnectingFrom previous: TerminalSessionController? = nil,
         retryingAfterPasswordHop retried: TerminalSessionController? = nil,
         inputDelivery: TerminalInputDelivery = .init(),
         persistentShellNotice: String? = nil,
         muxAccessMode: TerminalMuxAccessMode = .interactive, requiresExistingMux: Bool = false,
         terminalSessionID: UUID? = nil) {
        self.target = target; self.connections = connections; self.focus = focus
        self.terminalSessionID = terminalSessionID
        requestedFont = target.font
        self.muxAccessMode = muxAccessMode; self.requiresExistingMux = requiresExistingMux
        self.inputDelivery = inputDelivery
        self.persistentShellNotice = persistentShellNotice.map { Self.boundedShellNotice($0) }
        unansweredInput = TerminalUnansweredInput(workspace: target.workspaceID.uuidString, machine: target.machineID,
            terminalSessionID: terminalSessionID)
        shellOnly = terminalSessionID != nil
        basePalette = target.basePalette
        route = target.routes[0]
        retriesDrop = previous?.dropped == true && previous?.target.workspaceID == target.workspaceID
            && previous?.target.revision == target.revision && previous?.target.machineID == target.machineID
            && previous?.terminalSessionID == terminalSessionID
        if let previous, previous.target.workspaceID == target.workspaceID,
           previous.target.revision == target.revision, previous.target.machineID == target.machineID,
           previous.terminalSessionID == terminalSessionID,
           let selected = previous.authenticatedSelection ?? previous.reconnectSelection,
           target.routes.contains(where: { $0.id == selected.routeID && $0.choices.contains(selected.authentication) }) {
            reconnectSelection = selected
            shellOnly = previous.shellOnly
        }
        if let retried, retried.target.workspaceID == target.workspaceID,
           retried.target.machineID == target.machineID,
           retried.terminalSessionID == terminalSessionID {
            let pending = retried.passwordHopRetryPlan
            let direct = retried.passwordMuxRetry
            retried.passwordHopRetryPlan = nil; retried.passwordMuxRetry = false
            if retried.target.revision == target.revision, retried.target.routes == target.routes,
               pending != nil || direct {
                passwordHopRetryPlan = pending; passwordMuxRetry = direct
                shellOnly = retried.shellOnly
            }
        }
    }

}

// MARK: - Presentation, clipboard and local input
extension TerminalSessionController {
    /// "Machine · Route", for labels that leave the session.
    private var destination: String { "\(target.machineName) · Machine \(target.machineID) · Route \(route.id)" }

    /// Re-themes the terminal. Startup and later view recreation both retain
    /// the latest font. Palette and font revisions use their existing model
    /// owners; changing appearance never creates another connection.
    func applyTheme(_ theme: WorkspaceDocument.Theme) {
        requestedFont = theme.font
        terminal?.setFont(NativeTerminalFonts.resolve(requestedFont))
        basePalette = theme.terminalBasePalette
        guard paletteChange == nil else { return }
        paletteChange = Task { [weak self] in
            while let self, !self.stopped, let runtime = self.runtime, let source = self.pump?.source,
                  let wanted = self.basePalette, wanted != self.appliedPalette {
                do { try await runtime.setBasePalette(wanted, source: source); self.appliedPalette = wanted }
                catch { break }
            }
            self?.paletteChange = nil
        }
    }

    var clipboardIsPresenting: Bool {
        clipboard?.isPresenting == true || historyInspection != nil || historyReturning || muxSearchPresented
    }
    var localInputNeedsDecision: Bool { localInputRecovery != nil || resolvingLocalInput }
    /// A local command editor blocks input. Its explicit Review transition is
    /// the one exception: it restores this same terminal's keyboard so the
    /// existing native paste review can bind to a fresh focus generation.
    var keyboardActivationBlocked: Bool {
        clipboard?.blocksKeyboardActivation == true || historyInspection != nil || historyReturning || muxSearchPresented
    }

    /// The fleet picker owns the text responder while open. Its machine/pane
    /// navigation may prepare a destination, but no late view build, caret or
    /// responder publication can enable shell input behind that picker.
    func setOverviewBlocking(_ blocked: Bool) {
        guard overviewBlocking != blocked else { return }
        overviewBlocking = blocked
        if blocked {
            cancelInputActivations()
            cancelInFlightPaste()
            localInputReset?.cancel()
            viewAttachment?.cancel()
            terminal?.input.retire(); keyboard?.suspend()
            connection?.muxControl?.inputRouting.discardPointers()
        }
    }

    /// A cancelled display build still owns its resources until it settles.
    /// The picker joins it before starting a competing pane/view transition.
    func waitForOverviewPresentation() async {
        if let viewAttachment { await viewAttachment.value }
        if let paneHandoff { await paneHandoff.value }
    }
    func beginMuxSearch() {
        guard !stopped, phase == .live, hasFocusedPresentation, !localInputNeedsDecision else { return }
        connection?.muxControl?.inputRouting.discardPointers()
        cancelInFlightPaste()
        muxSearchPresented = true
        viewAttachment?.cancel()
        terminal?.input.retire()
    }
    func endMuxSearch(resumingView: Bool = true) {
        guard muxSearchPresented else { return }
        muxSearchPresented = false
        if resumingView { showView() }
    }
    func inspectOutput() {
        guard !stopped, phase == .live, hasFocusedPresentation, !clipboardIsPresenting, !localInputNeedsDecision else { return }
        connection?.muxControl?.inputRouting.discardPointers()
        interactionProblem = nil; clipboard?.requestCopy()
    }
    func paste() {
        guard !isViewingOnly, !stopped, phase == .live, hasFocusedPresentation, !clipboardIsPresenting, !localInputNeedsDecision else { return }
        connection?.muxControl?.inputRouting.discardPointers()
        interactionProblem = nil; clipboard?.requestPaste()
    }
    private var canPasteIntoSelection: Bool {
        !isViewingOnly && !stopped && phase == .live && hasFocusedPresentation
            && !clipboardIsPresenting && !overviewBlocking && !paneNavigationBusy
            && pasteRoutingIsCurrent
    }

    private var pasteRoutingIsCurrent: Bool {
        guard let routing = connection?.muxControl?.inputRouting.current else { return true }
        return routing.ready && !routing.retired && routing.destination != nil
            && routing.destination == displayedMuxDestination
    }

    func paste(items: [String]) {
        guard canPasteIntoSelection else { return }
        do { paste(text: try TerminalPasteReview.joinedText(items)) }
        catch { inputFailed(error) }
    }

    /// The system paste control may need to activate a hidden keyboard. An
    /// already-active keyboard owns its paste synchronously, even during redraw.
    func paste(text: String) {
        guard !text.isEmpty, canPasteIntoSelection, pasteActivation == nil,
              let view = terminal, view.isSceneActive, let source = pump?.source,
              !view.input.isWaitingForPasteProjection else { return }
        connection?.muxControl?.inputRouting.discardPointers()
        interactionProblem = nil
        if view.input.canRequestPaste {
            if clipboard?.paste(text: text) == true { return }
        }

        // Activation can suspend. Bound and validate the value before retaining
        // it for a first frame, using the same policy as the native responder.
        do {
            _ = try TerminalPasteReview(text: text, keyboardID: view.input.session.id,
                                        focus: view.input.session.originalFocus)
        } catch {
            interactionProblem = Self.describe(error)
            return
        }
        let destination = displayedMuxDestination
        let activity = view.sceneActivityGeneration
        pasteActivation = Task { [weak self] in
            guard let self else { return }
            defer { self.pasteActivation = nil }
            @MainActor func stillSelected() -> Bool {
                !Task.isCancelled && self.canPasteIntoSelection && self.terminal === view
                    && view.isSceneActive && view.sceneActivityGeneration == activity
                    && self.pump?.source == source && self.displayedMuxDestination == destination
            }
            guard stillSelected() else { return }
            await self.focus?.activateKeyboard(showKeyboard: false, source: source)
            let input = view.input
            for _ in 0..<100 {
                guard stillSelected(), view.input === input else { return }
                if input.canRequestPaste, self.clipboard?.paste(text: text) == true {
                    return
                }
                do { try await Task.sleep(for: .milliseconds(50)) } catch { return }
            }
            if stillSelected(), view.input === input {
                self.interactionProblem = "This terminal is not ready for input yet. Paste again in a moment."
            }
        }
    }

    /// Exact session + pane identity for binding an explicit user-initiated
    /// in-flight paste across iOS's transient "Allow Paste" deactivation.
    var currentSessionIdentity: TerminalSessionIdentity? {
        guard !stopped, phase == .live else { return nil }
        return TerminalSessionIdentity(
            sessionIncarnation: id,
            paneID: displayedMuxDestination?.paneID,
            muxDestination: displayedMuxDestination
        )
    }

    /// Updates the narrow in-flight paste gate on scene lifecycle changes.
    /// `.background` immediately cancels any preserved paste; `.inactive`
    /// preserves ONLY an explicit user-initiated Allow Paste within its tight
    /// timeout while general delayed taps still cancel via sceneActivityGeneration.
    func setSceneLifecyclePhase(_ lifecyclePhase: TerminalSceneLifecyclePhase) {
        inFlightPasteGate.setPhase(lifecyclePhase)
        if lifecyclePhase == .background {
            cancelInFlightPaste()
        }
    }

    func cancelInFlightPaste() {
        inFlightPasteGate.cancel()
        inFlightPasteResume?.cancel()
        inFlightPasteResume = nil
    }

    /// Preserves ONLY an explicit user-initiated paste (from `PasteButton` or
    /// `NativeTerminalInputView.paste(_:)`) across a transient `.active ->
    /// .inactive -> .active` system "Allow Paste" alert, bound to the exact
    /// `TerminalSessionIdentity` and a tight <= 10s timeout.
    func pasteAcrossTransientDeactivation(text: String) {
        guard let view = terminal else { return }
        enqueueInFlightAllowPaste(text: text, from: view)
    }

    private func enqueueInFlightAllowPaste(text: String, from view: NativeTerminalView) {
        guard !text.isEmpty, !isViewingOnly, !stopped, phase == .live,
              terminal === view, !clipboardIsPresenting, !overviewBlocking,
              !paneNavigationBusy, pasteRoutingIsCurrent,
              focus?.retainsSelectionDuringTransientDeactivation(controllerID: id, machineID: target.machineID) == true,
              let source = pump?.source,
              let identity = currentSessionIdentity,
              inFlightPasteGate.phase != .background,
              inFlightPasteResume == nil,
              !view.input.isWaitingForPasteProjection else { return }
        connection?.muxControl?.inputRouting.discardPointers()
        interactionProblem = nil
        if inFlightPasteGate.phase == .active, view.isSceneActive,
           clipboard?.paste(text: text) == true {
            return
        }
        do {
            _ = try inFlightPasteGate.begin(text: text, identity: identity)
        } catch {
            interactionProblem = Self.describe(error)
            return
        }
        let expectedDestination = displayedMuxDestination
        inFlightPasteResume = Task { [weak self, weak view] in
            guard let self else { return }
            defer {
                self.inFlightPasteResume = nil
            }
            @MainActor func stillValidForInFlightPaste() -> Bool {
                guard !Task.isCancelled, let view, !self.stopped, self.phase == .live,
                      !self.isViewingOnly, !self.clipboardIsPresenting, !self.overviewBlocking,
                      !self.paneNavigationBusy, self.pasteRoutingIsCurrent,
                      self.terminal === view, self.pump?.source == source,
                      self.displayedMuxDestination == expectedDestination,
                      self.currentSessionIdentity == identity,
                      self.inFlightPasteGate.phase != .background,
                      self.focus?.retainsSelectionDuringTransientDeactivation(
                          controllerID: self.id, machineID: self.target.machineID
                      ) == true else {
                    return false
                }
                return self.inFlightPasteGate.hasPendingPaste(for: identity)
            }

            var requestedActivation = false
            while stillValidForInFlightPaste() {
                guard let view else { break }
                if self.inFlightPasteGate.phase == .active,
                   self.canPasteIntoSelection,
                   view.isSceneActive {
                    if !view.input.canRequestPaste, !requestedActivation {
                        requestedActivation = true
                        await self.focus?.activateKeyboard(showKeyboard: false, source: source)
                        continue
                    }
                    if self.clipboard?.canDeliverPaste == true {
                        if let readyText = self.inFlightPasteGate.takeReadyPaste(for: identity) {
                            _ = self.clipboard?.paste(text: readyText)
                        }
                        return
                    }
                } else {
                    requestedActivation = false
                }
                do { try await Task.sleep(for: .milliseconds(50)) } catch { break }
            }
            self.inFlightPasteGate.cancel()
        }
    }
    func composeCommand() {
        guard !isViewingOnly, !stopped, phase == .live, hasFocusedPresentation, !clipboardIsPresenting,
              !overviewBlocking, !paneNavigationBusy else { return }
        connection?.muxControl?.inputRouting.discardPointers()
        interactionProblem = nil; clipboard?.requestCommandDraft()
    }

    /// A draft is tied to the exact displayed view/source/mux visit. Returning
    /// from its local editor may replace the retired keyboard, but never switch
    /// machines, revisit a pane, reconnect, or create a remote terminal.
    private func restoreCommandDraftFocus(view: NativeTerminalView, source: TerminalSource,
                                          destination: TerminalMuxInputRouting.Destination?) async throws -> TerminalCommandDraftDestination {
        func checkDestination() throws {
            try Task.checkCancellation()
            guard !isViewingOnly, !stopped, phase == .live, presentationVisible, !overviewBlocking,
                  terminal === view, pump?.source == source, displayedMuxDestination == destination,
                  clipboard?.isPresenting == true, clipboard?.blocksKeyboardActivation == false,
                  paneHandoff == nil, requestedMuxPane == nil,
                  focus?.shows(controllerID: id, machineID: target.machineID) == true,
                  connection?.muxControl?.inputRouting.current.destination == destination,
                  connection?.muxControl?.inputRouting.current.ready != false else {
                throw CancellationError()
            }
        }
        try checkDestination()
        guard let focus else { throw TerminalCommandDraftError.unavailable }
        await focus.activateKeyboard()
        try checkDestination()
        guard view.input.session.originalFocus.source == source,
              view.input.canReviewPaste else {
            throw TerminalCommandDraftError.unavailable
        }
        return TerminalCommandDraftDestination(source: source,
            mux: connection?.muxControl?.inputRouting.current.destination)
    }
    func dismissInteractionProblem() { interactionProblem = nil }

    /// The owner is captured by the sheet, never looked up again through a
    /// possibly different selected machine when that sheet is dismissed.
    func inspectHistory() -> TerminalHistoryInspection? {
        guard !stopped, phase == .live, hasFocusedPresentation, !clipboardIsPresenting, !localInputNeedsDecision,
              let runtime, let source = pump?.source else { return nil }
        connection?.muxControl?.inputRouting.discardPointers()
        interactionProblem = nil
        terminal?.input.retire()
        let history = history
        let inspection = TerminalHistoryInspection(runtime: runtime, source: source,
            destination: destination,
            prepare: { await history?.waitUntilSettled() },
            onClose: { [weak self] id, bookmark, failure in
                guard let self, self.historyInspection?.id == id else { return }
                self.historyInspection = nil
                if !self.stopped, self.presentationVisible {
                    // Done returns to the view where this inspection began.
                    // Only Show in Terminal replaces an earlier return target.
                    if let bookmark { self.historyReturnBookmark = bookmark }
                    if let failure {
                        self.interactionProblem = "The earlier viewing position could not be restored: \(failure)"
                    }
                }
            })
        historyInspection = inspection
        return inspection
    }

    func returnFromHistorySearch() {
        guard !stopped, phase == .live, hasFocusedPresentation, !clipboardIsPresenting, !localInputNeedsDecision,
              historyReturn == nil, let bookmark = historyReturnBookmark, let runtime,
              bookmark.source == pump?.source else { return }
        historyReturnBookmark = nil; historyReturning = true
        terminal?.input.retire()
        let history = history
        historyReturn = Task { [weak self] in
            guard let self else { return }
            await history?.waitUntilSettled()
            do { try await runtime.restoreHistoryBookmark(bookmark, source: bookmark.source) }
            catch {
                if !self.stopped, self.presentationVisible {
                    self.interactionProblem = "The earlier viewing position could not be restored: \(Self.describe(error))"
                }
            }
            self.historyReturning = false; self.historyReturn = nil
        }
    }

    /// Closing a workspace or replacing its ended controller releases plaintext
    /// and prevents an in-flight teardown from capturing it again afterwards.
    func discardRetainedOutput() {
        retainEndedOutput = false; retainedOutput = nil; retainedOutputFailure = nil
    }

    /// The person has read what an ended connection left known about their
    /// input. A durable notice leaves the screen only after its exact epochs
    /// have been acknowledged, without clearing any newer notice meanwhile.
    func dismissInputDelivery() {
        guard inputNoticeDismissal == nil else { return }
        inputNoticeFailure = nil
        guard inputDelivery.previousSessionUncertain else { inputDelivery = .init(); return }
        let shown = inputDelivery, reviewed = inputRecoveryRecords
        inputNoticeDismissal = Task { [self] in
            defer { inputNoticeDismissal = nil }
            do {
                // Even an empty retry needs a successful durable publication:
                // the earlier write may have committed before reporting failure.
                try await connections.journal.acknowledgeRecovery(reviewed)
                let current = try await connections.journal.records().filter {
                    $0.hasRecoveryNotice && $0.belongsTo(workspaceID: target.workspaceID,
                        machineID: target.machineID, terminalSessionID: terminalSessionID)
                }
                // A replacement controller can inherit the visible notice
                // before it has loaded the exact journal snapshots. Present
                // those records first; this tap must not dismiss unseen epochs.
                let unchanged = inputRecoveryRecords == reviewed
                inputRecoveryRecords = current
                if unchanged && current.isEmpty && inputDelivery == shown {
                    inputDelivery = .init()
                } else if !current.isEmpty { inputDelivery.setRecoveryNotice(true) }
            } catch {
                // Even an error after atomic publication is not a durability
                // receipt. Keep the banner until another explicit dismissal;
                // a fresh snapshot lets that retry cope with ambiguous writes.
                if let current = try? await connections.journal.records() {
                    inputRecoveryRecords = current.filter {
                        $0.hasRecoveryNotice && $0.belongsTo(workspaceID: target.workspaceID,
                            machineID: target.machineID, terminalSessionID: terminalSessionID)
                    }
                }
                inputNoticeFailure = "The earlier session notice could not be dismissed: \(Self.describe(error)) Try Dismiss again."
            }
        }
    }

    private func inputFailed(_ error: Error) {
        if let recovery = keyboard?.recovery,
           error is TerminalKeyboardError || (error as? TerminalInputError) == .capacity {
            localInputRecovery = recovery
            interactionProblem = nil
            return
        }
        // Rejected UIKit edits and local queue admission are not SSH failures.
        // In particular TerminalKeyboardError.capacity is a different type from
        // the coordinator's capacity error, and must not close a live terminal.
        if let failure = error as? TerminalKeyboardError {
            switch failure {
            case .capacity:
                interactionProblem = "The keyboard's local buffer is full. The rejected edit was not queued; earlier admitted input is unchanged."
            case .invalidRange, .encoding:
                interactionProblem = "This keyboard edit could not be encoded and was not queued. The connection is still open."
            case .blocked:
                interactionProblem = "The keyboard could not complete its local handoff. Pending input remains on its original terminal."
            case .unavailable, .transitionInProgress:
                interactionProblem = "The keyboard is unavailable or changing focus. This edit was not accepted."
            }
            return
        }
        // Rejected local text is not a transport failure. In particular an
        // oversized/unsafe clipboard must not tear down a working SSH session.
        switch error as? TerminalInputError {
        case .capacity:
            interactionProblem = "Input was not accepted because a local text or buffer limit was reached. No rejected input will be sent automatically."
        case .unsafePaste:
            interactionProblem = "The clipboard contains terminal control characters and was not pasted."
        case .emptyInput:
            interactionProblem = "There is no text to paste."
        default: fail(Self.describe(error))
        }
    }

    /// Observe the actual local queue without replacing the native responder's
    /// observer. One exact session owns this subscription through replacement.
    private func observeKeyboardRecovery(_ keyboard: TerminalKeyboardSession) throws {
        if let old = keyboardRecoveryObservation { old.keyboard.removeStateObserver(old.token) }
        keyboardRecoveryObservation = nil
        let token = try keyboard.observeState { [weak self, weak keyboard] in
            guard let self, let keyboard, !self.stopped, self.keyboard === keyboard else { return }
            if self.localInputRecovery != nil, keyboard.recovery == nil,
               keyboard.phase == .suspending || keyboard.phase == .retired,
               !self.resolvingLocalInput, self.presentationVisible {
                self.interactionProblem = "The keyboard was interrupted. Pending local input was discarded; earlier admitted input was not replayed."
            }
            self.localInputRecovery = keyboard.recovery
        }
        keyboardRecoveryObservation = (keyboard, token)
        localInputRecovery = keyboard.recovery
    }

    private func retireKeyboardRecovery() {
        localInputReset?.cancel()
        if let old = keyboardRecoveryObservation { old.keyboard.removeStateObserver(old.token) }
        keyboardRecoveryObservation = nil; localInputRecovery = nil
    }

    /// The buttons retain both the responder identity and its single-use blocked
    /// decision. A replacement pane/view or an old banner cannot consume them.
    private func recoveryKeyboard(_ recovery: TerminalKeyboardRecovery, retrying: Bool) throws
        -> (TerminalKeyboardSession, NativeTerminalView) {
        guard !stopped, phase == .live, presentationVisible, !overviewBlocking,
              !clipboardIsPresenting, !resolvingLocalInput, localInputReset == nil,
              paneHandoff == nil, viewAttachment == nil, requestedMuxPane == nil,
              focus?.shows(controllerID: id, machineID: target.machineID) == true,
              let keyboard, let view = terminal, view.input.session === keyboard,
              keyboard.id == recovery.keyboardID, keyboard.originalFocus == recovery.focus,
              keyboard.recovery == recovery, pump?.source == recovery.focus.source,
              !retrying || view.renderer.admittedFrame?.isLive == true,
              connection?.muxControl.map({ $0.inputRouting.current.ready
                  && $0.inputRouting.current.destination == displayedMuxDestination }) ?? true else {
            throw TerminalInputError.stale
        }
        return (keyboard, view)
    }

    func retryLocalInput(_ recovery: TerminalKeyboardRecovery) {
        do {
            let (keyboard, view) = try recoveryKeyboard(recovery, retrying: true)
            try keyboard.retryLocalAdmission(expectedRecovery: recovery.id)
            interactionProblem = nil
            view.requestKeyboard(true)
        } catch {
            if !stopped { interactionProblem = "Pending input was not retried: \(Self.describe(error))" }
        }
    }

    func discardLocalInput(_ recovery: TerminalKeyboardRecovery) {
        do {
            let (keyboard, view) = try recoveryKeyboard(recovery, retrying: false)
            resolvingLocalInput = true
            do { try keyboard.discardLocalAdmission(expectedRecovery: recovery.id) }
            catch { resolvingLocalInput = false; throw error }
            // This retires the native responder, not the SSH connection. The
            // keyboard's existing shutdown owns releases for admitted held keys.
            view.input.retire()
            interactionProblem = nil
            let source = recovery.focus.source, mux = displayedMuxDestination
            localInputReset = Task { [weak self, weak view, keyboard] in
                await keyboard.waitUntilSuspended()
                guard let self else { return }
                defer { self.localInputReset = nil; self.resolvingLocalInput = false }
                guard !Task.isCancelled, !self.stopped, self.phase == .live,
                      self.presentationVisible, !self.overviewBlocking, !self.clipboardIsPresenting,
                      self.keyboard === keyboard, let view, self.terminal === view,
                      self.pump?.source == source, self.displayedMuxDestination == mux,
                      self.connection?.muxControl.map({ $0.inputRouting.current.ready
                          && $0.inputRouting.current.destination == mux }) ?? true,
                      self.focus?.shows(controllerID: self.id, machineID: self.target.machineID) == true else { return }
                // A new keyboard is created only for this still-visible source.
                // No text, terminal opening, connection or route is retried here.
                await self.focus?.activateKeyboard()
            }
        } catch {
            if !stopped { interactionProblem = "Pending input was not discarded: \(Self.describe(error))" }
        }
    }

}

// MARK: - Pane handoff and session selection
extension TerminalSessionController {
    /// Settle the old responder's composition and releases locally before asking
    /// for another pane. Admitted bytes keep their old writer; this does not wait
    /// for network delivery. The new pane gets a fresh view and focus only after
    /// its output has reached the canonical model.
    func showPane(_ paneID: Int) {
        guard let control = connection?.muxControl else { return }
        do { showPane(try control.inputRouting.navigation(pane: paneID)) }
        catch { if !stopped { interactionProblem = "The pane switch was not completed: \(Self.describe(error))" } }
    }

    /// Next/previous keys keep the original ring witness through the same
    /// handoff as swipes; rebuilding from the numeric ID would turn a relative
    /// choice into an explicit picker request.
    func showPane(_ plan: TerminalMuxInputRouting.NavigationPlan) {
        do { _ = try startPaneHandoff(plan) }
        catch { if !stopped { interactionProblem = "The pane switch was not completed: \(Self.describe(error))" } }
    }

    /// A gesture's task owns and joins local keyboard cleanup. Its captured
    /// target is checked again after every potentially suspended preparation.
    func navigatePane(_ plan: TerminalMuxInputRouting.NavigationPlan) async throws {
        try Task.checkCancellation()
        guard let task = try startPaneHandoff(plan) else { return }
        await withTaskCancellationHandler { await task.value } onCancel: { task.cancel() }
        try Task.checkCancellation()
    }

    var paneNavigationBusy: Bool {
        paneHandoff != nil || viewAttachment != nil || requestedMuxPane != nil || localInputReset != nil || localInputNeedsDecision
    }

    private func startPaneHandoff(_ plan: TerminalMuxInputRouting.NavigationPlan) throws -> Task<Void, Never>? {
        let paneID = plan.paneID
        // A deliberate pane switch must not silently discard a blocked queue.
        // The operator resolves its original-source Retry/Discard decision first.
        guard !localInputNeedsDecision else { throw TerminalKeyboardError.blocked }
        guard !stopped, phase == .live, paneHandoff == nil, viewAttachment == nil,
              presentationVisible, !clipboardIsPresenting,
              focus?.shows(controllerID: id, machineID: target.machineID) == true,
              let control = connection?.muxControl else { throw TerminalInputError.unavailable }
        try control.inputRouting.validateNavigation(plan)
        guard paneID != control.current.shown || requestedMuxPane != nil else { return nil }
        cancelInputActivations()
        cancelInFlightPaste()
        requestedMuxPane = paneID
        requestedMuxNavigation = plan
        // A tab still opening from an earlier New Tab must not take over
        // while this choice waits for its keyboard handoff.
        control.notePaneChoice(plan)
        paneHandoff = Task { [weak self] in
            guard let self else { return }
            defer {
                self.paneHandoff = nil
                // Selecting the already-shown pane can cancel an unprocessed
                // request and produce no new transport notification.
                self.muxInputChanged(control.inputRouting.current, control: control)
            }
            do {
                if let keyboard = self.keyboard, keyboard.acceptsInput {
                    let vacant = try await keyboard.handoff(to: nil)
                    // Ownership of the handoff result is ours even if hiding or
                    // cancellation raced its return. No invisible stream leaks.
                    _ = try await self.connections.coordinator.suspend(vacant)
                } else {
                    self.keyboard?.suspend()
                    await self.keyboard?.waitUntilSuspended()
                }
                try Task.checkCancellation()
                guard !self.stopped, self.phase == .live, self.hasFocusedPresentation,
                      self.connection?.muxControl === control,
                      control.current.panes.contains(where: { $0.paneId == paneID }) else {
                    throw TerminalInputError.stale
                }
                try control.inputRouting.validateNavigation(plan)
                // Retire, rather than merely pause, the old drawable/caret.
                // Its in-flight GPU completions cannot target the new view.
                self.presenter?.acceptsFrames = false
                self.terminal?.retire(); self.terminal = nil
                self.presenter?.view = nil
                self.displayedMuxDestination = nil; self.lastViewportRevision = 0
                let clipboard = self.clipboard
                clipboard?.retire(); self.clipboard = nil; self.presenter?.clipboard = nil
                await clipboard?.waitUntilSettled()
                if let presentation = self.presentation, !presentation.isRetired {
                    try presentation.request(false, source: presentation.source)
                    await presentation.waitUntilSettled()
                }
                if let history = self.history {
                    try history.request(top: nil, source: history.source)
                    await history.waitUntilSettled()
                }
                self.historyReturnBookmark = nil
                try Task.checkCancellation()
                guard !self.stopped, self.phase == .live, self.hasFocusedPresentation,
                      self.connection?.muxControl === control,
                      control.current.panes.contains(where: { $0.paneId == paneID }) else {
                    throw TerminalInputError.stale
                }
                try control.request(plan)
            } catch {
                self.requestedMuxPane = nil; self.requestedMuxNavigation = nil
                // A switch that never reached the transport must not keep a
                // New Tab's tab in the background.
                control.abandonPaneChoice(plan)
                // The plan can expire after handoff succeeds but before the
                // old view is retired. Its responder is already gone; keeping
                // that drawable would block showView from rebuilding input.
                if self.keyboard?.phase == .retired {
                    self.presenter?.acceptsFrames = false
                    self.terminal?.retire(); self.terminal = nil; self.presenter?.view = nil
                    self.displayedMuxDestination = nil; self.lastViewportRevision = 0
                    let clipboard = self.clipboard
                    clipboard?.retire(); self.clipboard = nil; self.presenter?.clipboard = nil
                    await clipboard?.waitUntilSettled()
                }
                if !self.stopped, !(error is CancellationError) {
                    self.interactionProblem = "The pane switch was not completed: \(Self.describe(error))"
                }
                // A failed pre-barrier admission preserves the old responder.
                // A failure after retirement may rebuild only the still-current
                // ready pane, never the rejected destination.
            }
        }
        return paneHandoff
    }

    /// This callback is independent of pane-title/search changes and rejects
    /// reordered cross-executor notifications. Readiness is model-consumption
    /// evidence; NativeTerminalView still requires its new rendered caret.
    private func muxInputChanged(_ state: TerminalMuxInputRouting.State, control: TerminalMuxControl) {
        guard !stopped, connection?.muxControl === control,
              state.revision == control.inputRouting.current.revision else { return }
        if !state.ready || displayedMuxDestination != state.destination {
            if displayedMuxDestination != state.destination {
                cancelInFlightPaste()
            }
            terminal?.input.retire()
            presenter?.acceptsFrames = false
            terminal?.renderer.setSceneActive(false)
        }
        guard state.ready, !state.retired, let selected = state.destination else {
            if state.destination == nil, phase == .live {
                // The shown pane closed. The transport opens another one by
                // itself; pending input stays bound to the closed pane.
                requestedMuxPane = nil; requestedMuxNavigation = nil
                // When it was the last pane there is none to open. Its frozen
                // view is released so the machine offers New Tab instead.
                if terminal != nil, muxState?.panes.isEmpty == true {
                    followTransportPane(control: control)
                }
            }
            return
        }
        if let requestedMuxPane, requestedMuxPane != selected.paneID { return }
        requestedMuxPane = nil; requestedMuxNavigation = nil
        guard paneHandoff == nil, focus?.shows(controllerID: id, machineID: target.machineID) == true else { return }
        if terminal != nil, displayedMuxDestination != selected {
            followTransportPane(control: control); return
        }
        showView()
    }

    /// The transport moved to another pane by itself: a tab this phone just
    /// opened, or another pane after the shown one closed. The old view,
    /// keyboard and clipboard are released as for a deliberate switch, then
    /// the new pane is shown, if there is one: after the last pane closed the
    /// machine shows New Tab. Nothing typed for the old pane follows it.
    private func followTransportPane(control: TerminalMuxControl) {
        guard !stopped, phase == .live, paneHandoff == nil, viewAttachment == nil, requestedMuxPane == nil else { return }
        paneHandoff = Task { [weak self] in
            guard let self else { return }
            defer {
                self.paneHandoff = nil
                self.muxInputChanged(control.inputRouting.current, control: control)
            }
            if let keyboard = self.keyboard, keyboard.acceptsInput,
               let vacant = try? await keyboard.handoff(to: nil) {
                _ = try? await self.connections.coordinator.suspend(vacant)
            } else {
                self.keyboard?.suspend()
                await self.keyboard?.waitUntilSuspended()
            }
            guard !self.stopped, self.connection?.muxControl === control else { return }
            self.presenter?.acceptsFrames = false
            self.terminal?.retire(); self.terminal = nil
            self.presenter?.view = nil
            self.displayedMuxDestination = nil; self.lastViewportRevision = 0
            let clipboard = self.clipboard
            clipboard?.retire(); self.clipboard = nil; self.presenter?.clipboard = nil
            await clipboard?.waitUntilSettled()
            if let presentation = self.presentation, !presentation.isRetired {
                try? presentation.request(false, source: presentation.source)
                await presentation.waitUntilSettled()
            }
            if let history = self.history {
                try? history.request(top: nil, source: history.source)
                await history.waitUntilSettled()
            }
            self.historyReturnBookmark = nil
        }
    }

    /// Metadata and readiness notifications are latest-value presentation, not
    /// a transcript or input authority. The observer reads them on MainActor,
    /// coalesces floods, and pauses UI work for offscreen machines. The exact
    /// control and routing revision are still checked before a responder changes.
    private func observeMux(_ control: TerminalMuxControl) {
        muxObservation = TerminalMuxObservation(control: control, initiallyActive: presentationVisible) {
            [weak self, weak control] state, routing in
            guard let self, let control, !self.stopped, self.connection?.muxControl === control else { return }
            let wasTooLarge = self.paneTooLargeToView
            self.muxState = state
            if state.paneTooLargeToView, self.requestedMuxPane == state.shown {
                self.requestedMuxPane = nil; self.requestedMuxNavigation = nil
            }
            if wasTooLarge != self.paneTooLargeToView { self.onChange?() }
            self.rememberPersistentShellOutcome(state)
            self.terminal?.remoteMouseGrabbed = state.mouseGrabbed && control.accessMode.permitsInput
            if let notice = state.notice, self.noticedMux !== control {
                self.noticedMux = control
                self.interactionProblem = notice
            }
            if let rejected = state.rejectedNavigation, rejected == self.requestedMuxNavigation {
                self.requestedMuxPane = nil; self.requestedMuxNavigation = nil
                if self.presentationVisible {
                    self.interactionProblem = "The pane list or selection changed. The swipe was cancelled; choose the pane again."
                }
            }
            self.muxInputChanged(routing, control: control)
        }
        // The observation above sleeps while the machine is off screen; this
        // wakes only when the machine gains its first unread pane or reads
        // its last, and reads the current answer rather than a stale one.
        control.observeUnread { [weak self, weak control] _ in
            Task { @MainActor [weak self, weak control] in
                guard let self, let control, !self.stopped, self.connection?.muxControl === control else { return }
                self.unreadMuxPanes = !control.current.unread.isEmpty
            }
        }
    }

    /// The machine's mux, which searches its panes' scrollback on the server;
    /// nil for a session that is a shell of its own.
    var isLiveDirectTerminal: Bool { !stopped && phase == .live && connection != nil && !attachedToMux }
    var muxControl: TerminalMuxControl? { stopped ? nil : connection?.muxControl }

    /// The device's network took a new route. A live session probes its
    /// server now and is reported lost if one liveness interval passes
    /// unanswered, instead of the usual several.
    func networkRouteChanged() {
        guard !stopped, phase == .live, let connection else { return }
        Task { await connection.networkRouteChanged() }
    }

    /// A prepared transport is disposable only before any terminal-opening
    /// intent or resource exists. MainActor callers reserve the exact owner and
    /// seal it in the same turn; a stale Ready snapshot is not permission.
    var canReleaseUnusedPreparation: Bool {
        !stopped && !settled && phase == .ready && startup == nil && connection != nil
            && !terminalRequested && !explicitTerminalRequested && pump == nil && runtime == nil
            && unadoptedModel == nil && !attached && keyboard == nil && terminal == nil
            && viewAttachment == nil && paneHandoff == nil && run == nil && cleanup == nil
    }

    @discardableResult
    func requestReleaseUnusedPreparation() -> Bool {
        guard canReleaseUnusedPreparation else { return false }
        requestStop()
        return true
    }

    func screenDidDisappear() { previousScreenView = terminal }

    /// A split observer can keep drawing when the workspace is reopened.
    /// Its first focused visit needs a text responder for the new screen.
    private func renewScreenViewIfNeeded() {
        guard let view = previousScreenView, view === terminal,
              viewAttachment == nil, paneHandoff == nil else { return }
        previousScreenView = nil
        clipboard?.retire()
        clipboard = nil
        presenter?.clipboard = nil
        presenter?.view = nil
        view.retire()
        terminal = nil
        displayedMuxDestination = nil
        lastViewportRevision = 0
    }

    func setPresentationVisible(_ visible: Bool) {
        let visible = visible && !stopped
        let focused = visible && focus?.shows(controllerID: id, machineID: target.machineID) == true
        if focused { renewScreenViewIfNeeded() }
        // A selected mux needs its first output before its view can attach. A
        // companion whose connection was replaced waits for explicit focus;
        // an empty tile must not consume or mark unseen pane output as read.
        let observing = visible && (focused || terminal != nil)
        presentationVisible = visible
        // Pending authentication belongs to this visible destination. Returning to
        // the same tab later must not revive its old prompt or queued attempt.
        if !focused, target.requiresAuthenticationPrompt, phase == .connecting { requestStop() }
        if observing { unseenShellOutput = false }
        muxObservation?.setActive(visible)
        // A visible split companion receives output but has no local input or
        // clipboard, and does not fit the pane to its tile. Existing navigation
        // retires its old keyboard through the acknowledged source-bound
        // handoff first.
        connection?.muxControl?.setSizeControlEnabled(focused)
        connection?.muxControl?.setVisible(observing)
        if !focused {
            connection?.muxControl?.inputRouting.discardPointers()
            // An observer stays in the window, so UIKit will not dismiss its
            // old edit menu or selection drag merely by detaching the view.
            if visible { terminal?.clearSelection() }
            terminal?.requestKeyboard(false)
        }
        terminal?.isUserInteractionEnabled = focused
        if let resize, !resize.isRetired {
            do { try resize.setActive(focused, source: resize.source) }
            catch { fail(Self.describe(error)) }
        }
        if let renderer = terminal?.renderer {
            do { try renderer.setFitsRemoteGrid(!focused || keepsSharedMuxSize) }
            catch { fail(Self.describe(error)) }
        }
        if !focused {
            cancelInputActivations()
            if focus?.retainsSelectionDuringTransientDeactivation(
                controllerID: id, machineID: target.machineID
            ) != true {
                cancelInFlightPaste()
            }
            // A delayed view/focus build must not navigate back to a machine
            // the user has already left. Its owner remains retained to join.
            viewAttachment?.cancel(); paneHandoff?.cancel()
            localInputReset?.cancel()
            interactionProblem = nil
            historyInspection?.retire()
            historyReturn?.cancel(); historyReturnBookmark = nil
            connection?.muxControl?.clearSearch()
        }
        // Frames need a view. A session that connected in the background turns
        // visible when its view attaches (attachView calls this again), so
        // that transition draws its first frame instead of one nobody saw.
        let muxReady = connection?.muxControl.map {
            $0.inputRouting.current.ready && $0.inputRouting.current.destination == displayedMuxDestination
        } ?? true
        let shown = visible && terminal != nil && requestedMuxPane == nil && muxReady
        clipboard?.setActive(shown && focused)
        presenter?.acceptsFrames = shown
        terminal?.renderer.setSceneActive(shown)
        if let presentation, !presentation.isRetired {
            do { try presentation.request(shown, source: presentation.source) }
            catch { fail(Self.describe(error)) }
        }
    }

    /// Installs only the source-matching keyboard published by navigation.
    func install(_ keyboard: TerminalKeyboardSession, showKeyboard: Bool = true) {
        guard !stopped, phase == .live, let terminal,
              terminal.input.session !== keyboard else { return }
        guard keyboard.originalFocus.source == pump?.source else {
            fail("The selected keyboard belongs to another terminal."); return
        }
        // An activation may have started before a read-only sheet opened and
        // completed its handoff afterwards. Seal that newly published responder
        // before it can acquire hardware input behind the inspection surface.
        guard focus?.shows(controllerID: id, machineID: target.machineID) == true,
              !overviewBlocking, !keyboardActivationBlocked, paneHandoff == nil, requestedMuxPane == nil,
              connection?.muxControl.map({ $0.inputRouting.current.ready
                  && $0.inputRouting.current.destination == displayedMuxDestination }) ?? true else {
            keyboard.suspend()
            focus?.inputRetired(controllerID: id, machineID: target.machineID)
            return
        }
        do {
            try terminal.replaceInputSession(keyboard)
            self.keyboard = keyboard
            try observeKeyboardRecovery(keyboard)
            clipboard?.inputInstalled()
            terminal.requestKeyboard(showKeyboard)
        } catch { keyboard.suspend(); fail(Self.describe(error)) }
    }

}

// MARK: - Session startup
extension TerminalSessionController {
    /// Authentication and terminal creation are separate admissions. A group
    /// can prepare an authenticated connection without creating a remote shell
    /// or running the mux command. Selection is checked again after prompts.
    func start(openTerminal: Bool = true) async {
        terminalRequested = terminalRequested || openTerminal
        guard phase == .idle, !stopped else { return }
        await startOwnedOperation()
    }

    /// A committed selection requests on-select/existing-only activation; the
    /// explicit Open Terminal action also authorizes a manual route. Requests
    /// arriving while authentication is suspended share its existing owner.
    func activateTerminal(explicit: Bool = false) async {
        guard !stopped else { return }
        terminalRequested = true
        explicitTerminalRequested = explicitTerminalRequested || explicit
        if phase == .idle { await start(); return }
        if let startup { await startup.value }
        guard !stopped, phase == .ready, shouldOpenTerminal else { return }
        await startOwnedOperation()
    }

    /// The app actually entered the background while remote creation was in
    /// flight. Join the same operation through normal cleanup; a potentially
    /// sent request keeps its journal evidence and is never silently retried.
    /// Authentication prompts and already-live sessions have separate owners.
    func suspendPendingTerminalCreation() {
        guard phase == .connecting, connection != nil, terminalRequested else { return }
        startup?.cancel()
    }

    private var shouldOpenTerminal: Bool {
        guard focus?.permitsTerminalCreation == true, terminalRequested,
              route.sessionCreation.permitsOpening(explicit: explicitTerminalRequested) else { return false }
        if explicitTerminalRequested { return true }
        // Attaching to existing mux panes, on a mux route or a direct route's
        // default mux, starts no shell. A shell after one ended or was lost,
        // including the fallback when a reattached mux is gone, waits for
        // New Session.
        guard route.mux || connection?.muxControl != nil
                || focus?.requiresNewSession(target.machineID) == false else { return false }
        return focus?.shows(controllerID: id, machineID: target.machineID) == true
    }

    /// Each operation retains all partially constructed resources. Teardown
    /// cancels and joins it; a late connection/view cannot outlive a settled UI.
    private func startOwnedOperation() async {
        discardHostKeyMismatch()
        phase = .connecting
        let id = UUID()
        startupID = id
        let job = Task { await self.performStart() }
        startup = job
        await withTaskCancellationHandler { await job.value } onCancel: { job.cancel() }
        // A Ready activation can resume first and reserve a newer operation
        // while this completed authentication wrapper is still suspended.
        // Its connecting phase belongs to that new owner, not failed startup.
        guard startupID == id else { return }
        startup = nil; startupID = nil
        if Task.isCancelled { requestStop() }
        if stopped || (phase != .live && phase != .ready) { await teardown() }
    }

    private func checkStarting() throws {
        try Task.checkCancellation()
        guard !stopped else { throw CancellationError() }
    }

    /// Never calls teardown: teardown must be able to join this task without a
    /// self-join. Retain each resource BEFORE the next cancellation check/await.
    private func performStart() async {
        do {
            try checkStarting()
            let prepared: WorkspaceSSHConnection
            // Preparing retires an ended local owner while preserving any
            // recovery notice; the route's own creation consent still applies.
            if let connection { prepared = connection }
            else { prepared = try await connectContinuingEarlierSessions() }
            self.connection = prepared
            try checkStarting()
            guard shouldOpenTerminal else { phase = .ready; return }
            let geometry = try TerminalSessionGeometry(columns: 80, rows: 24)
            guard let (connection, pump) = try await openTerminal(on: prepared, geometry: geometry) else {
                phase = .ready
                return
            }
            self.pump = pump
            // An earlier launch ended, killed by iOS or the person, before
            // the machine answered input sent to it.
            if unansweredInput.takeFromEarlierLaunch(), !inputDelivery.unanswered { inputDelivery.endedUnanswered() }
            if let control = connection.muxControl {
                attachedToMux = true
                // Once the person has attached to an existing shared terminal,
                // retries must keep that intent. A missing mux cannot turn
                // an observation reconnect into a newly created SSH shell.
                requiresExistingMux = true
                // The last connection to this pane, perhaps before a relaunch,
                // ended before its server confirmed input sent to it.
                if control.current.inputUnconfirmed, !inputDelivery.unanswered { inputDelivery.endedUnanswered() }
                observeMux(control)
                control.setSizeControlEnabled(hasFocusedPresentation)
                control.setVisible(hasFocusedPresentation || (presentationVisible && terminal != nil))
            }
            try checkStarting()
            let presenter = TerminalFramePresenter(source: pump.source, connection: connection)
            presenter.onUnavailable = { [weak self] reason in
                self?.fail("The display is unavailable (\(Self.describe(reason))).")
            }
            presenter.onInterruptedInput = { [weak self] outcomes in
                guard let self else { return }
                var delivery = self.inputDelivery
                delivery.record(outcomes, serverConfirms: self.attachedToMux)
                if delivery != self.inputDelivery { self.inputDelivery = delivery }
            }
            self.presenter = presenter
            let model = try NativeTerminalModel(source: pump.source, geometry: geometry)
            unadoptedModel = model
            if let palette = basePalette { try model.setBasePalette(palette); appliedPalette = palette }
            let coordinator = connections.coordinator
            // A mux pane's output is the mux's to report: output still on its
            // way when the machine leaves the screen was already seen.
            let hiddenOutput: (@Sendable () -> Void)? = connection.muxControl != nil ? nil : { @Sendable [weak self] in
                Task { @MainActor [weak self] in
                    guard let self, !self.stopped, !self.presentationVisible else { return }
                    self.unseenShellOutput = true
                }
            }
            let unansweredInput = unansweredInput
            let runtime = TerminalModelRuntime(model: model, coordinator: coordinator,
                                               delivery: presenter, initiallyVisible: false,
                                               hiddenOutput: hiddenOutput,
                                               awaitingAnswer: { unansweredInput.set($0) })
            self.runtime = runtime; unadoptedModel = nil
            let source = pump.source
            let resize = TerminalViewportResize(source: source, initial: geometry) { geometry in
                do {
                    return try await connection.requestResize(geometry, source: source)
                } catch NativeSSHError.busy { return .busy }
            }
            self.resize = resize
            resize.onFailure = { [weak self] error in self?.fail(Self.describe(error)) }
            // The model keeps the selected history row while output arrives and
            // while this machine is hidden, so returning finds the same place.
            let history = TerminalHistorySelection(source: source) { top, source in
                try await runtime.setViewport(top: top, source: source)
            }
            self.history = history
            history.onFailure = { [weak self] error in self?.fail(Self.describe(error)) }
            let presentation = TerminalPresentationVisibility(source: source, initiallyVisible: false) { visible, source in
                try await runtime.setVisible(visible, source: source)
            }
            self.presentation = presentation
            presentation.onFailure = { [weak self] error in self?.fail(Self.describe(error)) }
            phase = .live
            dropped = false
            let run = Task {
                try await pump.run(consumer: runtime) { geometry, appliedSource in
                    // Retirement can race the MainActor hop after the pump's
                    // stop check. Ignore only this retired owner, never a source
                    // mismatch or an invalid model-completion notification.
                    try await MainActor.run {
                        guard !resize.isRetired else { return }
                        try resize.didApply(geometry, source: appliedSource)
                    }
                }
            }
            self.run = run
            // The observer is NOT the task joined by teardown. A pump ending
            // naturally can therefore request cleanup without awaiting itself.
            runObserver = Task { [weak self] in
                let result = await run.result
                await self?.pumpEnded(result)
            }
            // The shell runs and its output arrives from here on. The machine on
            // screen gets its view now; one connecting in the background gets
            // it when the user switches to it (showView).
            if focus?.shows(controllerID: id, machineID: target.machineID) == true {
                showView()
                await viewAttachment?.value
            }
        } catch TerminalSessionJournalError.reviewRequired {
            if !stopped { phase = .failed("The previous session on this machine is still closing. Try again in a moment.") }
        } catch let failure as ConnectFailure {
            if !stopped { dropped = retriesDrop && !failure.answered; phase = .couldNotConnect(failure.help) }
        } catch {
            if !stopped { phase = .failed(Self.describe(error)) }
        }
    }

    /// A missing or incompatible mux can fall back only under a direct
    /// route's own creation policy. A prepared manual route stays unopened.
    private func openTerminal(on prepared: WorkspaceSSHConnection, geometry: TerminalSessionGeometry)
        async throws -> (WorkspaceSSHConnection, TerminalSessionPump)? {
        do { return (prepared, try await prepared.openTerminal(geometry: geometry)) }
        catch let failure as TerminalMuxError {
            guard !requiresExistingMux, target.routes.contains(where: { !$0.mux }) else { throw failure }
            Self.log.info("No usable mux on \(self.target.machineID, privacy: .public). Checking direct SSH.")
            // Cleanup failure must retain this exact connection for retry.
            try await connections.manager.close(connectionID: prepared.id)
            self.connection = nil
            try checkStarting()
            if rememberPasswordMuxFallback() {
                throw ConnectFailure(help: .init(title: "Couldn't attach to \(target.machineName)",
                    message: "This machine's mux is unavailable. Choose Retry to sign in again over direct SSH. No new shell has been opened.",
                    remedy: .none))
            }
            shellOnly = true
            let direct = try await connectContinuingEarlierSessions()
            self.connection = direct
            try checkStarting()
            guard shouldOpenTerminal else { return nil }
            return (direct, try await direct.openTerminal(geometry: geometry))
        }
    }
}

// MARK: - Native view and input routing
extension TerminalSessionController {
    /// Puts a live session on screen: the scene's keyboard, the Metal view and
    /// what follows the view. Idempotent; teardown joins it.
    func showView() {
        guard !stopped, !overviewBlocking, phase == .live, presentationVisible, !clipboardIsPresenting,
              focus?.shows(controllerID: id, machineID: target.machineID) == true,
              viewAttachment == nil, paneHandoff == nil, requestedMuxPane == nil,
              connection?.muxControl?.inputRouting.current.ready != false else { return }
        renewScreenViewIfNeeded()
        guard terminal == nil else { return }
        viewAttachment = Task { [weak self] in
            await self?.attachView()
            self?.viewAttachment = nil
            // A -> B -> A may return before A's cancelled build joins. Retry
            // only after that exact owner ends, and only if A is current again.
            self?.showView()
        }
    }

    private func attachView() async {
        guard let pump, let runtime, let presenter else { return }
        let expectedMux = connection?.muxControl?.inputRouting.current.destination
        func checkLive() throws {
            try Task.checkCancellation()
            guard !stopped, !overviewBlocking, phase == .live, presentationVisible, !clipboardIsPresenting,
                  focus?.shows(controllerID: id, machineID: target.machineID) == true,
                  requestedMuxPane == nil,
                  connection?.muxControl?.inputRouting.current.destination == expectedMux,
                  connection?.muxControl?.inputRouting.current.ready != false else { throw CancellationError() }
        }
        do {
            try checkLive()
            guard let focus else { throw TerminalKeyboardError.unavailable }
            attached = true
            let keyboard = try await focus.attach(controllerID: id, machineID: target.machineID, source: pump.source, encoder: runtime)
            self.keyboard = keyboard
            try observeKeyboardRecovery(keyboard)
            try checkLive()
            // Recreated pane views continue the canonical font revision rather
            // than resetting it to one after a prior pinch/text-size change.
            await fontRevisionChange?.value
            try checkLive()
            var configuration = Self.renderConfiguration(font: requestedFont)
            configuration.fontRevision = appliedFontRevision
            configuration.fitsRemoteGrid = keepsSharedMuxSize
            configuration.localViewportEnabled = keepsSharedMuxSize && prefersReadableViewport
            let view = try await NativeTerminalView(session: keyboard, configuration: configuration, readOnly: isViewingOnly)
            terminal = view
            try checkLive()
            displayedMuxDestination = expectedMux
            presenter.view = view
            let clipboard = try NativeTerminalClipboardController(terminal: view,
                destinationLabel: "\(target.machineName)\nMachine \(target.machineID) · Route \(route.id)"
                    + (expectedMux.map { " · Pane \($0.paneID)" } ?? ""),
                commandDestination: TerminalCommandDraftDestination(source: pump.source, mux: expectedMux))
            self.clipboard = clipboard; presenter.clipboard = clipboard
            clipboard.onFailure = { [weak self] error in self?.interactionProblem = Self.describe(error) }
            let source = pump.source
            clipboard.onCommandDraftFocus = { [weak self, weak view] in
                guard let self, let view else { throw TerminalCommandDraftError.unavailable }
                return try await self.restoreCommandDraftFocus(view: view, source: source, destination: expectedMux)
            }
            view.onHistoryViewportRequest = { [weak self] top in self?.selectHistory(top) }
            view.onKeyboardRequest = { [weak self, weak view] in
                guard let view else { return }
                self?.requestKeyboardFromTap(in: view)
            }
            view.onDeferredAllowPaste = { [weak self, weak view] text in
                guard let view else { return }
                self?.enqueueInFlightAllowPaste(text: text, from: view)
            }
            view.onFontSizeChange = { [weak self] size in self?.focus?.fontSizeChanged(size) }
            view.onFontRevision = { [weak self] revision in self?.applyFontRevision(revision) }
            view.onViewportChange = { [weak self] viewport in self?.propose(viewport) }
            view.onLocalViewportChange = { [weak self, weak view] enabled in
                guard let self, let view, !self.stopped, self.terminal === view,
                      self.displayedMuxDestination == expectedMux,
                      self.connection?.muxControl?.inputRouting.current.destination == expectedMux else { return }
                guard self.prefersReadableViewport != enabled else { return }
                self.prefersReadableViewport = enabled
                // A captured canvas swipe cannot revive if the user switches
                // into local pan and back before its delayed completion.
                self.viewportModeGeneration = UUID()
            }
            if let control = connection?.muxControl, let expectedMux {
                configureMuxPointer(view, control: control, destination: expectedMux)
            } else {
                configureDirectPointer(view)
            }
            view.onFailure = { [weak self, weak view] error in
                guard let self, let view, self.terminal === view else { return }
                self.inputFailed(error)
            }
            view.onInputRetired = { [weak self, weak view] in
                guard let self, let view, self.terminal === view else { return }
                self.connection?.muxControl?.inputRouting.discardPointers()
                self.clipboard?.inputRetired()
                self.focus?.inputRetired(controllerID: self.id, machineID: self.target.machineID)
            }
            view.onKeyboardDismissed = { [weak self, weak view] in
                guard let self, let view else { return }
                self.restorePointerFocus(afterHiding: view)
            }
            // The theme can change while Metal pipelines are being loaded.
            // Reconcile after installing the revision callback so that the
            // first visible frame cannot silently retain that earlier face.
            view.setFont(NativeTerminalFonts.resolve(requestedFont))
            setPresentationVisible(presentationVisible)
            view.requestKeyboard(presentationVisible)
        } catch {
            let superseded = Task.isCancelled || stopped || overviewBlocking || !presentationVisible || clipboardIsPresenting
                || focus?.shows(controllerID: id, machineID: target.machineID) != true
                || connection?.muxControl?.inputRouting.current.destination != expectedMux
            if superseded || error is CancellationError {
                terminal?.retire(); terminal = nil; presenter.view = nil
                keyboard?.suspend(); focus?.inputRetired(controllerID: id, machineID: target.machineID)
            } else { fail(Self.describe(error)) }
        }
    }

    /// Releases go to the original gesture owner even after a pane switch.
    /// New presses require the original view and visit to still be selected.
    private func configureMuxPointer(_ view: NativeTerminalView, control: TerminalMuxControl,
                                     destination: TerminalMuxInputRouting.Destination) {
        view.remoteMouseGrabbed = control.current.mouseGrabbed && control.accessMode.permitsInput
        guard control.accessMode.permitsInput else { return }
        view.onRemotePointer = { [weak self, weak control, weak view] event, cancelled, _ in
            guard let control, case .button(let phase, let button, let gesture) = event.action else { return false }
            if phase == .up {
                if cancelled { control.cancelPointer(gesture: gesture, destination: destination); return true }
            } else {
                guard let self, let view, self.canSubmitHardwarePointer(view),
                      self.connection?.muxControl === control, self.displayedMuxDestination == destination,
                      self.paneHandoff == nil else { return false }
            }
            return (try? control.pointer(phase: phase, button: button, gesture: gesture,
                column: Int(event.column), row: Int(event.row), modifiers: event.modifiers,
                destination: destination)) != nil
        }
        view.onRemoteScroll = { [weak self, weak control, weak view] steps, column, row in
            guard let self, let control, let view else { return }
            self.submitPointer(.wheel(steps: steps, column: column, row: row),
                destination: destination, control: control, view: view)
        }
        view.onRemoteClick = { [weak self, weak control, weak view] column, row in
            guard let self, let control, let view else { return }
            self.submitPointer(.click(column: column, row: row),
                destination: destination, control: control, view: view)
        }
    }

    private func configureDirectPointer(_ view: NativeTerminalView) {
        view.onRemotePointer = { [weak self, weak view] event, cancelled, capturedKeyboard in
            guard case .button(let phase, _, let gesture) = event.action else { return false }
            if phase == .up {
                if cancelled { capturedKeyboard.cancelPointer(gesture: gesture); return true }
            } else {
                guard let self, let view, self.canSubmitHardwarePointer(view),
                      self.connection?.muxControl == nil, view.input.session === capturedKeyboard else { return false }
            }
            return (try? capturedKeyboard.pointer(event)) != nil
        }
        view.onRemoteScroll = { [weak self, weak view] steps, column, row in
            guard let self, let view else { return }
            self.submitDirectPointer(.wheel(steps: steps), column: column, row: row, view: view)
        }
        view.onRemoteClick = { [weak self, weak view] column, row in
            guard let self, let view else { return }
            self.submitDirectPointer(.click, column: column, row: row, view: view)
        }
    }

    private func canSubmitHardwarePointer(_ view: NativeTerminalView) -> Bool {
        !stopped && !overviewBlocking && phase == .live && presentationVisible && !clipboardIsPresenting
            && !localInputNeedsDecision && terminal === view && view.isSceneActive
            && focus?.shows(controllerID: id, machineID: target.machineID) == true
    }

    private func submitPointer(_ action: TerminalMuxInputRouting.PointerAction,
                               destination: TerminalMuxInputRouting.Destination,
                               control: TerminalMuxControl, view: NativeTerminalView) {
        guard !stopped, !overviewBlocking, phase == .live, presentationVisible, !clipboardIsPresenting,
              focus?.shows(controllerID: id, machineID: target.machineID) == true,
              paneHandoff == nil, terminal === view, connection?.muxControl === control,
              displayedMuxDestination == destination else { return }
        do {
            switch action {
            case .click(let column, let row):
                try control.click(column: column, row: row, destination: destination)
            case .wheel(let steps, let column, let row):
                try control.scroll(steps: steps, column: column, row: row, destination: destination)
            case .button(let phase, let button, let gesture, let column, let row, let modifiers):
                try control.pointer(phase: phase, button: button, gesture: gesture, column: column, row: row,
                                    modifiers: modifiers, destination: destination)
            }
        } catch TerminalInputError.stale {
            // A retired or not-yet-presentable visit is not a broken session.
        } catch {
            interactionProblem = "The gesture was not accepted: \(Self.describe(error)). It will not be replayed."
        }
    }

    private func submitDirectPointer(_ action: TerminalPointerAction, column: Int, row: Int,
                                     view: NativeTerminalView) {
        guard !stopped, !overviewBlocking, phase == .live, presentationVisible,
              !clipboardIsPresenting, !localInputNeedsDecision, terminal === view,
              view.isSceneActive, connection?.muxControl == nil,
              focus?.shows(controllerID: id, machineID: target.machineID) == true,
              let projection = view.renderer.pointerProjection else { return }
        do {
            let event = try TerminalPointerEvent(action: action, column: column, row: row, frame: projection.frame)
            try view.input.session.pointer(event)
        } catch TerminalInputError.stale {
            // The original grid has gone away; no mouse bytes were admitted.
        } catch {
            interactionProblem = "The gesture was not accepted: \(Self.describe(error)). Try it again when terminal input is ready."
        }
    }

    private func cancelInputActivations() {
        tapActivation?.cancel()
        pasteActivation?.cancel()
        pointerFocusActivation?.cancel()
    }

    /// A terminal tap belongs to the view that received it. It can arrive
    /// while dismissal is still installing a pointer-only responder.
    private func requestKeyboardFromTap(in view: NativeTerminalView) {
        guard tapActivation == nil, terminal === view, view.isSceneActive,
              !isViewingOnly, hasFocusedPresentation, !keyboardActivationBlocked else { return }
        let activity = view.sceneActivityGeneration
        let pointer = pointerFocusActivation
        tapActivation = Task { [weak self, weak view] in
            guard let self else { return }
            defer { self.tapActivation = nil }
            await pointer?.value
            guard !Task.isCancelled, let view, self.terminal === view, view.isSceneActive,
                  view.sceneActivityGeneration == activity, self.hasFocusedPresentation,
                  !self.stopped, self.phase == .live, !self.isViewingOnly,
                  !self.overviewBlocking, !self.keyboardActivationBlocked,
                  self.pasteRoutingIsCurrent else { return }
            await self.focus?.activateKeyboard(showKeyboard: true, source: view.source)
        }
    }

    /// Dismissing the software keyboard retires its IME callbacks and held
    /// keys first. One owned activation then publishes a new same-source focus
    /// for pointer input without making its responder first responder.
    private func restorePointerFocus(afterHiding view: NativeTerminalView) {
        guard terminal === view else { return }
        tapActivation?.cancel()
        guard pointerFocusActivation == nil, !stopped, phase == .live,
              presentationVisible, view.isSceneActive,
              !overviewBlocking, !keyboardActivationBlocked,
              focus?.shows(controllerID: id, machineID: target.machineID) == true else { return }
        let source = view.source, activity = view.sceneActivityGeneration
        pointerFocusActivation = Task { [weak self, weak view] in
            guard let self else { return }
            defer { self.pointerFocusActivation = nil }
            guard !Task.isCancelled, let view, self.terminal === view, view.isSceneActive,
                  view.sceneActivityGeneration == activity,
                  self.presentationVisible, !self.stopped, !self.overviewBlocking,
                  !self.keyboardActivationBlocked else { return }
            await self.focus?.activateKeyboard(showKeyboard: false, source: source)
        }
    }

}

// MARK: - Route selection and authentication
extension TerminalSessionController {
    /// Retire earlier owners so a new connection can start. An earlier
    /// session that ended with an unknown input outcome is acknowledged here
    /// rather than shown: the operator sees the live screen and has nothing to
    /// decide. An owner whose cleanup is still running holds the start briefly.
    private func connectContinuingEarlierSessions() async throws -> WorkspaceSSHConnection {
        for attempt in 0..<20 {
            let records = try await connections.journal.records()
            var recovered = records.filter {
                $0.hasRecoveryNotice && $0.belongsTo(workspaceID: target.workspaceID,
                    machineID: target.machineID, terminalSessionID: terminalSessionID)
            }
            for record in records
                where record.blocksNewSession
                    && record.belongsTo(workspaceID: target.workspaceID,
                        machineID: target.machineID, terminalSessionID: terminalSessionID) {
                try checkStarting()
                guard record.canResolve else {
                    Self.log.info("earlier session on \(self.target.machineID, privacy: .public) (\(record.state.rawValue, privacy: .public)) is still open")
                    continue
                }
                let continued = try await connections.journal.continueAfterInterruption(record)
                if continued.hasRecoveryNotice {
                    recovered.removeAll { $0.id == continued.id }
                    recovered.append(continued)
                }
            }
            // A failed acknowledgement only leaves the record for the next
            // connection to acknowledge; it never blocks this one.
            if !recovered.isEmpty {
                do { try await connections.journal.acknowledgeRecovery(recovered) }
                catch { Self.log.info("earlier input outcome not yet acknowledged: \(Self.describe(error), privacy: .public)") }
            }
            inputRecoveryRecords = []
            do { return try await connectFirstReachable() }
            catch TerminalSessionJournalError.reviewRequired where attempt < 19 {
                try await Task.sleep(for: .milliseconds(250))
            }
        }
        throw TerminalSessionJournalError.reviewRequired
    }

    /// `answered`: the machine or its jump host gave an answer a retry would
    /// get again (another host key, every key refused), or this phone's own
    /// policy refused. That never retries. Any other failure (no route
    /// answered, a reset or timeout before sign-in finished) ends a retry as
    /// another drop, and each retry checks the host key before signing in.
    private struct ConnectFailure: Error { let help: WorkspaceConnectionHelp; var answered = true }

    private static func isAnswer(_ error: Error) -> Bool {
        switch error {
        case let failure as SSHAuthenticationError: failure != .busy
        case let failure as NativeSSHError: failure == .invalidInput || failure.isMachineAnswer
        case let failure as WorkspaceSSHConnectionError:
            failure == .capacity || failure == .stale || failure == .promptedHopRetryRequired
        default: true
        }
    }
    /// Each failed route, for `idevicesyslog` or Console: the screen shows
    /// only the explanation.
    private static let log = Logger(subsystem: "org.frankenterm.mobile", category: "connect")

    /// A new, fully authorized transport for each configured key. Only a proven
    /// unsigned public-key refusal advances within a route. Routes change only
    /// for initial reachability failures, before any key has been refused.
    private func connectFirstReachable() async throws -> WorkspaceSSHConnection {
        let onTailnet = WorkspaceRouteNetwork.deviceTailnetAddress() != nil
        let device = "this \(UIDevice.current.model)"
        var unreachable: [WorkspaceConnectionHelp] = []
        let candidates = target.attemptOrder().filter { !(shellOnly && $0.mux) }
        guard !candidates.isEmpty else {
            throw ConnectFailure(help: .init(title: "Couldn't connect to \(target.machineName)",
                message: "No direct SSH route is ready to open a new shell on this device.", remedy: .none))
        }
        var plan = try makeRouteAttemptPlan(candidates: candidates)
        while let attempt = plan.current {
            try checkStarting()
            guard let candidate = candidates.first(where: { $0.id == attempt.selection.routeID }) else {
                throw TerminalRouteAttemptPlanError.invalidRoutes
            }
            route = candidate
            credentialID = attempt.selection.credentialID
            let hostKeyGeneration = hostKeyMismatchGeneration
            do {
                let connected = try await connections.manager.connect(workspaceID: target.workspaceID,
                    expectedRevision: target.revision, machineID: target.machineID, routeID: candidate.id,
                    authentication: attempt.selection.authentication, confirmedByUser: true,
                    attachMux: requiresExistingMux || (!shellOnly && (!candidate.requiresAuthenticationPrompt || candidate.mux)),
                    muxAccessMode: muxAccessMode, requiresExistingMux: requiresExistingMux,
                    selection: candidate.selectedConnection,
                    authenticationPrompters: connections.authenticationPrompters(for: id),
                    terminalSessionID: terminalSessionID)
                // Retain the owner before any following operation can throw.
                // performStart checks cancellation before opening the channel.
                connection = connected
                authenticatedSelection = try plan.connected(attempt)
                passwordHopRetryPlan = nil; passwordMuxRetry = false
                return connected
            } catch is CancellationError {
                passwordHopRetryPlan = nil; passwordMuxRetry = false
                plan.cancel()
                throw CancellationError()
            } catch TerminalSessionJournalError.reviewRequired {
                try checkStarting(); plan.cancel()
                throw TerminalSessionJournalError.reviewRequired
            } catch {
                // The awaited manager owns and settles the failed transport.
                // Local cancellation wins before another candidate is selected.
                try checkStarting()
                if let mismatch = error as? WorkspaceSSHConnectionHostKeyMismatch {
                    passwordHopRetryPlan = nil; passwordMuxRetry = false
                    _ = try plan.failed(.terminal, attempt: attempt)
                    // A late refusal cannot repopulate details discarded while
                    // the app entered the background or this presentation was
                    // retired. A temporary system prompt does not retire it.
                    // The factory binds the failed hop; retain it only for the
                    // exact workspace and destination this owner attempted.
                    if hostKeyGeneration == hostKeyMismatchGeneration,
                       focus?.permitsHostKeyMismatchCapture == true,
                       mismatch.workspaceID == target.workspaceID,
                       mismatch.expectedRevision == target.revision,
                       mismatch.machineID == target.machineID,
                       mismatch.destinationRouteID == candidate.id {
                        hostKeyMismatch = mismatch
                    }
                    Self.log.error("SSH host-key mismatch stopped a connection.")
                    throw ConnectFailure(help: .init(title: "Host Key Changed",
                        message: "The host key changed. Sign-in stopped. Verify this server’s identity independently before updating the workspace.",
                        remedy: .none))
                }
                Self.log.error("route \(candidate.id, privacy: .public) sign-in failed: \(String(describing: error), privacy: .private)")
                if error as? WorkspaceSSHConnectionError == .promptedHopRetryRequired {
                    throw try promptedHopFailure(candidate, attempt: attempt, plan: &plan)
                }
                if let failure = error as? NativeSSHError, failure.isCredentialRefused {
                    let message: String
                    if candidate.selectedConnection == nil, case .publicKey = attempt.selection.authentication {
                        if try plan.failed(.credentialRefused, attempt: attempt) != nil { continue }
                        message = "The machine refused all keys for this route. Authorize your public key there or use Choose Route and Sign-In on the machine page."
                    } else {
                        _ = try plan.failed(.terminal, attempt: attempt)
                        message = "Sign-in was refused. Retry uses the same route and methods. For alternatives, open Choose Route and Sign-In on the machine page."
                    }
                    throw ConnectFailure(help: .init(title: "Couldn't connect to \(target.machineName)",
                        message: message, remedy: .none))
                }
                if let failure = error as? NativeSSHError, failure.isUnreachable {
                    let machine = candidate.jumpHost == nil ? target.machineName : "The jump host for \(target.machineName)"
                    let help = WorkspaceConnectionHelp(failure: failure, machine: machine, host: candidate.networkHost,
                        port: candidate.networkPort, onTailnet: onTailnet, device: device)
                        ?? .init(title: "Couldn't connect to \(target.machineName)", message: Self.describe(error), remedy: .none)
                    if plan.hasCredentialRefusal {
                        if candidate.promptingJump { passwordHopRetryPlan = plan }
                        _ = try plan.failed(.unreachable, attempt: attempt)
                        throw ConnectFailure(help: help)
                    }
                    unreachable.append(help)
                    if try plan.failed(.unreachable, attempt: attempt) != nil { continue }
                    break
                }
                _ = try plan.failed(.terminal, attempt: attempt)
                throw ConnectFailure(help: .init(title: "Couldn't connect to \(target.machineName)",
                                                 message: Self.describe(error), remedy: .none),
                                     answered: Self.isAnswer(error))
            }
        }
        throw ConnectFailure(help: WorkspaceConnectionHelp.best(unreachable)
            ?? .init(title: "Couldn't connect to \(target.machineName)", message: "No route answered.", remedy: .none),
            answered: false)
    }

    /// A jump host that prompted for credentials must never be retried
    /// automatically, even if another destination key is available.
    private func promptedHopFailure(_ candidate: TerminalSessionRoute, attempt: TerminalRouteAttemptPlan.Attempt,
                                    plan: inout TerminalRouteAttemptPlan) throws -> ConnectFailure {
        let message: String
        if candidate.selectedConnection == nil, case .publicKey = attempt.selection.authentication {
            let hasNext = try rememberPasswordHopRefusal(attempt, plan: &plan)
            message = hasNext
                ? "The destination refused this key. Choose Retry to sign into the jump host again and try the next configured key."
                : """
                The destination refused all configured keys. Add your public key to ~/.ssh/authorized_keys there \
                or use Choose Route and Sign-In on the machine page.
                """
        } else {
            passwordHopRetryPlan = nil
            _ = try plan.failed(.terminal, attempt: attempt)
            message = """
                The destination refused sign-in. Retry uses the same route and methods and prompts for jump host sign-in again. \
                For alternatives, open Choose Route and Sign-In on the machine page.
                """
        }
        return ConnectFailure(help: .init(title: "Couldn't connect to \(target.machineName)", message: message, remedy: .none))
    }

    func makeRouteAttemptPlan(candidates: [TerminalSessionRoute]) throws -> TerminalRouteAttemptPlan {
        let candidates = candidates.filter { !(shellOnly && $0.mux) }
        if let pending = passwordHopRetryPlan, let selected = pending.current?.selection,
           candidates.contains(where: { $0.id == selected.routeID && $0.choices.contains(selected.authentication) }) {
            passwordHopRetryPlan = nil
            return pending
        }
        passwordHopRetryPlan = nil
        // Ordinary reconnects prefer the authenticated key. A fresh explicit
        // attempt otherwise starts in configured order within this target.
        let prior = authenticatedSelection ?? reconnectSelection
        let preferred = prior.flatMap { selected in
            candidates.contains(where: { $0.id == selected.routeID && $0.choices.contains(selected.authentication) })
                ? selected : nil
        }
        return try TerminalRouteAttemptPlan(routes: candidates.map {
            .init(routeID: $0.id, authenticationChoices: $0.choices)
        }, preferring: preferred)
    }

    /// Called only for the factory's positive unsigned destination-key refusal,
    /// never for a failed hop, password, signature or ambiguous network result.
    @discardableResult
    func rememberPasswordHopRefusal(_ attempt: TerminalRouteAttemptPlan.Attempt,
                                    plan: inout TerminalRouteAttemptPlan) throws -> Bool {
        guard target.routes.contains(where: { $0.id == attempt.selection.routeID && $0.promptingJump }),
              case .publicKey = attempt.selection.authentication else { throw TerminalRouteAttemptPlanError.staleAttempt }
        let next = try plan.failed(.credentialRefused, attempt: attempt)
        passwordHopRetryPlan = next == nil ? nil : plan
        return next != nil
    }

    /// Existing-only mux failure grants no new login or shell. Preserve only
    /// the direct-route choice for the person's next explicit Retry.
    @discardableResult
    func rememberPasswordMuxFallback() -> Bool {
        guard route.requiresAuthenticationPrompt, target.routes.contains(where: { !$0.mux }) else { return false }
        shellOnly = true; passwordMuxRetry = true
        return true
    }

}

// MARK: - Display configuration and teardown
extension TerminalSessionController {
    /// A resolved installed face and the user's phone-local text size. Missing
    /// desktop fonts have a visible substitution in machine details.
    static var renderConfiguration: NativeTerminalRenderConfiguration {
        renderConfiguration(font: nil)
    }
    static func renderConfiguration(font: WorkspaceDocument.Font?) -> NativeTerminalRenderConfiguration {
        var configuration = NativeTerminalRenderConfiguration()
        let resolved = NativeTerminalFonts.resolve(font)
        configuration.fontName = resolved.primary.postScriptName
        configuration.fallbackFontNames = resolved.fallbackNames
        let saved = UserDefaults.standard.double(forKey: fontSizeKey)
        if NativeTerminalView.fontSizes.contains(saved) { configuration.fontPointSize = saved }
        return configuration
    }
    /// The text size the user last chose, in points, for every terminal.
    static let fontSizeKey = "terminal.fontPointSize"

    /// Shows this terminal's text at `size` points.
    func setFontSize(_ size: Double) { terminal?.setFontPointSize(size) }

    func setReadableViewport(_ enabled: Bool) {
        guard canAdjustLocalViewport else { return }
        terminal?.setLocalViewportEnabled(enabled)
    }

    func revealViewportCursor() {
        guard canAdjustLocalViewport, prefersReadableViewport else { return }
        terminal?.revealCursor()
    }

    /// The renderer took a new font; the model's next frames must say so or
    /// they are not drawn. One change at a time reaches the runtime, and the
    /// newest revision wins (a pinch makes several).
    private func applyFontRevision(_ revision: UInt64) {
        wantedFontRevision = max(wantedFontRevision, revision)
        guard fontRevisionChange == nil else { return }
        fontRevisionChange = Task { [weak self] in
            while let self, !self.stopped, let runtime = self.runtime, let source = self.pump?.source,
                  self.wantedFontRevision > self.appliedFontRevision {
                let wanted = self.wantedFontRevision
                do {
                    try await runtime.setFontRevision(wanted, source: source)
                    self.appliedFontRevision = wanted
                } catch {
                    if !self.stopped { self.fail(Self.describe(error)) }
                    break
                }
            }
            self?.fontRevisionChange = nil
        }
    }

    /// User-facing text: an error's own description when it has one.
    static func describe(_ error: any Error) -> String {
        (error as? LocalizedError)?.errorDescription ?? String(describing: error)
    }

    /// Only a reported nonzero exit code or signal names how the shell ended;
    /// libssh2 cannot tell a reported zero from an absent exit status.
    static func describe(_ end: TerminalSessionEnd) -> String {
        switch end {
        case let .completed(completion):
            switch completion.remoteExit {
            case let .exitStatus(status): "The shell exited with status \(status)."
            case let .signal(signal): "The shell ended on signal \(signal)."
            case nil: "The shell exited."
            }
        case .peerOutputEnded: "The machine closed the session."
        case .cancelled: "Disconnected."
        case .disconnected: "The connection to the machine was lost."
        case .transportFailed: "The connection to the machine failed."
        case .consumerFailed: "The terminal couldn't show this session's output."
        case .ownershipConflict: "Another window took over this session."
        }
    }

    /// One latest-value owner coalesces layouts until the pump reports actual
    /// canonical application. There is no timer, optimistic model resize, or
    /// generation-less retry that can target a replacement terminal.
    private func propose(_ viewport: NativeTerminalViewport) {
        guard !keepsSharedMuxSize, !stopped, phase == .live, presentationVisible,
              focus?.shows(controllerID: id, machineID: target.machineID) == true,
              let resize, viewport.source == resize.source,
              viewport.revision > lastViewportRevision,
              let rows = UInt32(exactly: viewport.rows),
              // At most TerminalSessionGeometry.maximumShownCells: the model
              // keeps both screens of it and the history that still fits.
              let columns = UInt32(exactly: viewport.columns),
              viewport.pixelWidth >= 0, viewport.pixelHeight >= 0,
              let geometry = try? TerminalSessionGeometry(columns: columns, rows: rows,
                  pixelWidth: UInt32(min(viewport.pixelWidth, 65_535)),
                  pixelHeight: UInt32(min(viewport.pixelHeight, 65_535))) else { return }
        do {
            try resize.propose(geometry, source: viewport.source)
            lastViewportRevision = viewport.revision
        } catch { fail(Self.describe(error)) }
    }

    private func selectHistory(_ top: Int64?) {
        guard !stopped, phase == .live, !clipboardIsPresenting, let history else { return }
        do { try history.request(top: top, source: history.source) }
        catch { fail(Self.describe(error)) }
    }

    private func sealLocalOwnership() {
        cancelInputActivations()
        cancelInFlightPaste()
        presentationVisible = false
        retireKeyboardRecovery()
        muxObservation?.retire()
        connection?.muxControl?.inputRouting.discardPointers()
        muxSearchPresented = false
        clipboard?.retire()
        historyInspection?.retire()
        historyReturn?.cancel(); historyReturnBookmark = nil
        paletteChange?.cancel()
        fontRevisionChange?.cancel(); paneHandoff?.cancel()
        requestedMuxPane = nil; requestedMuxNavigation = nil
        connection?.muxControl?.inputRouting.removeObserver()
        interactionProblem = nil
        presenter?.acceptsFrames = false
        presentation?.retire()
        terminal?.retire()
        keyboard?.suspend()
        resize?.retire()
        history?.retire()
        pump?.requestStop()
    }

    /// Revokes even an in-flight handshake's authority to publish a diagnostic.
    /// Failed transport cleanup intentionally does not call this: a refusal
    /// remains reviewable after every network resource has closed.
    func discardHostKeyMismatch() {
        hostKeyMismatchGeneration = UUID()
        hostKeyMismatch = nil
    }

    /// Synchronous disappearance/close barrier, before SwiftUI schedules cleanup.
    func requestStop() {
        discardHostKeyMismatch()
        passwordHopRetryPlan = nil; passwordMuxRetry = false
        stopCurrentOperation()
    }

    /// A different path must not turn unconfirmed input into permission to
    /// replay it. Seal immediately and carry the settled warning to its owner.
    func requestRouteChange() {
        preserveUnansweredOnStop = true
        requestStop()
    }

    private func stopCurrentOperation() {
        if !stopped, phase == .connecting || phase == .ready || phase == .live {
            phase = .ended(Self.describe(TerminalSessionEnd.cancelled))
        }
        stopped = true
        startup?.cancel(); viewAttachment?.cancel()
        sealLocalOwnership()
    }

    /// A display that cannot show this session's output must not keep sending
    /// it input. The pump's observer joins cleanup outside its own run task.
    private func fail(_ message: String) {
        guard !stopped, phase == .live else { return }
        phase = .failed(message)
        sealLocalOwnership()
    }

    private func pumpEnded(_ end: Result<TerminalSessionEnd, Error>) async {
        guard !stopped else { return }
        if let control = connection?.muxControl {
            control.endQueries()
            muxState = control.current
            rememberPersistentShellOutcome(control.current)
        }
        if phase == .live {
            switch end {
            case let .success(reason):
                switch reason {
                case .disconnected, .transportFailed: dropped = true
                default: break
                }
                if let failure = connection?.muxControl?.current.failure {
                    phase = .ended("The machine's FrankenTerm mux ended the session: \(failure)")
                } else {
                    phase = .ended(Self.describe(reason))
                }
            case let .failure(error):
                dropped = error is TerminalTransportError || (error as? NativeSSHError)?.isConnectionFailure == true
                phase = .failed(Self.describe(error))
            }
        }
        await teardown()
    }

    func stop() async { requestStop(); await teardown() }
    func retryCleanup() async { guard !settled else { return }; await teardown() }

    /// All callers join one cleanup job. Failure retains the actual owners, and
    /// a later explicit retry resumes cleanup, not connection or shell creation.
    private func teardown() async {
        guard !settled else { return }
        stopCurrentOperation()
        let owned: (id: UUID, task: Task<Void, Never>)
        if let cleanup { owned = cleanup }
        else {
            let id = UUID()
            let task = Task { await self.performTeardown() }
            owned = (id, task); cleanup = owned
        }
        await owned.task.value
        if cleanup?.id == owned.id { cleanup = nil }
    }

    /// No view, keyboard or clipboard worker may outlive its session.
    /// Interrupt the native connection first so pending startup can unwind.
    private func joinSessionWork() async {
        // Interrupt an already-published native connection promptly. Startup may
        // still be in openTerminal/view creation; it never joins this cleanup.
        if let connection { try? await connections.manager.close(connectionID: connection.id) }
        if let startup { await startup.value }
        startup = nil
        if let viewAttachment { await viewAttachment.value }
        if let inputNoticeDismissal { await inputNoticeDismissal.value }
        if let localInputReset { await localInputReset.value; self.localInputReset = nil }
        if let pasteActivation { await pasteActivation.value }
        if let inFlightPasteResume { await inFlightPasteResume.value; self.inFlightPasteResume = nil }
        if let tapActivation { await tapActivation.value }
        if let pointerFocusActivation { await pointerFocusActivation.value; self.pointerFocusActivation = nil }
        if let paneHandoff { await paneHandoff.value; self.paneHandoff = nil }
        sealLocalOwnership()
        if let muxObservation { await muxObservation.close(); self.muxObservation = nil }
    }

    private func joinPresentationWork() async {
        if let clipboard {
            await clipboard.waitUntilSettled()
            presenter?.clipboard = nil; self.clipboard = nil
        }
        if let presentation {
            await presentation.waitUntilSettled()
            self.presentation = nil
        }
        if let resize { await resize.waitUntilSettled(); self.resize = nil }
        if let history { await history.waitUntilSettled(); self.history = nil }
        if let inspection = historyInspection { await inspection.waitUntilSettled(); historyInspection = nil }
        if let historyReturn { await historyReturn.value; self.historyReturn = nil; historyReturning = false }
        if let paletteChange { await paletteChange.value; self.paletteChange = nil }
        if let fontRevisionChange { await fontRevisionChange.value; self.fontRevisionChange = nil }
    }

    private func performTeardown() async {
        cleanupFailure = nil
        await joinSessionWork()
        var failure: Error?
        if let connection {
            // Native I/O stops now; a bound epoch deliberately refuses final
            // publication until responders and outcome delivery have joined.
            try? await connections.manager.close(connectionID: connection.id)
        }
        if let pump {
            do { try await pump.disconnect() } catch { failure = error }
        }
        if let run { _ = await run.result }
        run = nil; runObserver = nil
        await joinPresentationWork()
        if attached, let source = pump?.source {
            do {
                // A live scene removes the exact binding and joins its sealed
                // responder. If the scene is gone, the captured keyboard below
                // still owns cleanup; coordinator.retire checks for any orphan.
                try await focus?.detach(machineID: target.machineID, source: source)
                attached = false
            } catch { failure = failure ?? error }
        }
        // Keep the model available while keyboard cleanup finishes its canonical
        // transaction. Native-view retirement alone does not join that work.
        if let keyboard {
            await keyboard.waitUntilSuspended()
            self.keyboard = nil
        }
        if !attached, let error = await settleTerminalModel() { failure = failure ?? error }
        if let model = unadoptedModel {
            do { try model.close(); unadoptedModel = nil }
            catch { failure = failure ?? error }
        }
        if let connection {
            do { try await closeConnection(connection) }
            catch { failure = failure ?? error }
        }
        if let failure {
            cleanupFailure = Self.describe(failure)
            connections.retainForCleanup(self)
        } else {
            presenter?.view = nil; presenter?.onUnavailable = nil; presenter?.onInterruptedInput = nil
            presenter = nil
            settled = true
            connections.releaseCleanup(id)
        }
    }

    /// Drain pending outcomes before closing the model. A failed retirement
    /// retains the pump for retry, but still attempts to close the runtime.
    private func settleTerminalModel() async -> Error? {
        var failure: Error?
        let coordinator = connections.coordinator
        if let pump {
            let presenter = self.presenter
            do {
                try await pump.reconcileStoppedOutcomes { records, source in
                    guard let presenter else { throw TerminalInputError.unavailable }
                    try await presenter.receive(records, source: source)
                }
                guard let connection else { throw TerminalInputError.unavailable }
                try await connection.prepareInputSettlement(source: pump.source)
                try await coordinator.retire(pump.source)
                self.pump = nil
            } catch { failure = failure ?? error }
        }
        if let runtime {
            if retainEndedOutput, !retainedCaptureAttempted {
                retainedCaptureAttempted = true
                do {
                    let document = try await runtime.captureOutputDocument(source: runtime.source)
                    if retainEndedOutput {
                        retainedOutput = TerminalRetainedOutput(source: runtime.source,
                            destination: destination, document: document)
                    }
                } catch {
                    if retainEndedOutput { retainedOutputFailure = Self.describe(error) }
                }
            }
            // A mux pane's server says below whether it confirmed the input.
            if dropped || preserveUnansweredOnStop, !attachedToMux, !inputDelivery.unanswered,
               await runtime.inputAwaitsAnswer() {
                inputDelivery.endedUnanswered()
            }
            do {
                try await runtime.close(); self.runtime = nil
                // This launch tells its own drops; the mark is for the next.
                unansweredInput.set(false)
            } catch { failure = failure ?? error }
        }
        return failure
    }

    private func closeConnection(_ connection: WorkspaceSSHConnection) async throws {
        defer {
            if let control = connection.muxControl {
                // Close may drain a final correlated creation receipt after
                // observation retired. Carry that final fact to any reconnect.
                control.endQueries()
                muxState = control.current
                rememberPersistentShellOutcome(control.current)
            }
            // Closing settles a mux pane's input: its server confirmed it or not.
            if dropped || preserveUnansweredOnStop,
               connection.muxControl?.current.inputUnconfirmed == true, !inputDelivery.unanswered {
                inputDelivery.endedUnanswered()
            }
        }
        // Keep this exact owner for retry if protected storage refuses the seal.
        try await connections.manager.close(connectionID: connection.id)
        self.connection = nil
    }
}
